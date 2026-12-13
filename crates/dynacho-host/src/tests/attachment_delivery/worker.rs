use super::*;
use axum::Json;
use axum::extract::{
    Path, State, WebSocketUpgrade,
    ws::{Message, WebSocket},
};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use std::collections::BTreeMap;
use std::sync::Mutex;

const GEN: &str = "gen-new";
const WS: &str = "ws-new";
pub(super) const SERVICE: &str = "service.compute.cloudflare";
pub(super) const CAPS: &[&str] = &[
    "workspace_files",
    "code_exec",
    "code_exec_js",
    "shell",
    "exec_stream",
];

#[derive(Default)]
pub(super) struct Worker {
    pub files: Mutex<BTreeMap<String, Vec<u8>>>,
    events: Mutex<Vec<String>>,
    pub ensure_patch: Mutex<Value>,
    pub ensure_error: Mutex<Option<&'static str>>,
    pub import_error: Mutex<Option<&'static str>>,
    pub ensured: Mutex<Vec<Value>>,
}

impl Worker {
    pub fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
    fn record(&self, event: &str) {
        self.events.lock().unwrap().push(event.into());
    }
    pub async fn start(self: &Arc<Self>) -> (String, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new()
            .route("/compute/sessions/{sid}/{method}", post(dispatch))
            .route("/compute/sessions/{sid}/files/import", post(import))
            .route("/compute/sessions/{sid}/exec/ws", get(stream))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        (
            url,
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        )
    }
}

async fn dispatch(
    State(worker): State<Arc<Worker>>,
    Path((sid, method)): Path<(String, String)>,
    Json(req): Json<Value>,
) -> Response {
    worker.record(&method);
    Json(match method.as_str() {
        "ensure" => {
            if let Some(code) = *worker.ensure_error.lock().unwrap() {
                let body = Json(json!({"code":code,"error":"private diagnostic"}));
                return (StatusCode::SERVICE_UNAVAILABLE, body).into_response();
            }
            worker.ensured.lock().unwrap().push(req);
            let mut res = json!({"session_id":sid,"provider_id":"cloudflare","service":SERVICE,"tier":"container","generation":GEN,"workspace_id":WS,"capabilities":CAPS});
            if let Some(patch) = worker.ensure_patch.lock().unwrap().as_object() {
                res.as_object_mut().unwrap().extend(patch.clone());
            }
            res
        }
        "capacity" => json!({"admission":"open","available_slots":4,"active_sessions":0}),
        "clear" => {
            worker.files.lock().unwrap().clear();
            Value::Null
        }
        "invoke_tool" => invoke(&worker, &req),
        _ => panic!("unexpected provider call {method}"),
    }).into_response()
}

fn invoke(worker: &Worker, req: &Value) -> Value {
    let files = worker.files.lock().unwrap();
    let args = &req["arguments"];
    let output = match req["tool_name"].as_str().unwrap() {
        "read_file" => files
            .get(args["path"].as_str().unwrap())
            .map_or_else(|| "absent".into(), |bytes| STANDARD.encode(bytes)),
        "run_command" => {
            let cmd = args["command"].as_str().unwrap();
            let Some((_, suffix)) = cmd.split_once("@dyna-job-result:") else {
                return json!({"ok":true,"output":"","summary":"","exit_code":0});
            };
            let job = suffix.split('@').next().unwrap();
            let marker = format!("@dyna-job-result:{job}@");
            let bytes = files
                .values()
                .next()
                .expect("file must exist before shell launch");
            format!(
                "{marker}0 42 {}{marker}",
                STANDARD.encode(STANDARD.encode(bytes))
            )
        }
        name => panic!("unexpected tool {name}"),
    };
    json!({"ok":true,"output":output,"summary":"ok","exit_code":0})
}

async fn import(
    State(worker): State<Arc<Worker>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    worker.record("import");
    assert_eq!(headers["x-nacho-expected-generation"], GEN);
    assert_eq!(headers["x-nacho-expected-workspace-id"], WS);
    let path = String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(headers["x-nacho-file-path"].as_bytes())
            .unwrap(),
    )
    .unwrap();
    if let Some(error) = *worker.import_error.lock().unwrap() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":error,"message":"private provider diagnostic"})),
        );
    }
    let mut files = worker.files.lock().unwrap();
    let created = !files.contains_key(&path);
    if !created && files[&path] != body {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"attachment_conflict"})),
        );
    }
    files.insert(path.clone(), body.to_vec());
    (
        StatusCode::OK,
        Json(
            json!({"generation":GEN,"workspace_id":WS,"path":path,"size_bytes":body.len(),"created":created}),
        ),
    )
}

async fn stream(
    State(worker): State<Arc<Worker>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    assert_eq!(headers["x-nacho-expected-generation"], GEN);
    worker.record("stream");
    (
        [("x-nacho-sandbox-generation", GEN)],
        ws.on_upgrade(move |socket| script(socket, worker)),
    )
        .into_response()
}

async fn script(mut socket: WebSocket, worker: Arc<Worker>) {
    let start = socket.recv().await.unwrap().unwrap();
    assert!(start.to_text().unwrap().contains("command"));
    let path = worker.files.lock().unwrap().keys().next().unwrap().clone();
    let nested = json!({"type":"tool_req","id":"read","method":"tools/call","params":{"name":"read_file","arguments":{"path":path}}});
    socket
        .send(Message::Text(nested.to_string().into()))
        .await
        .unwrap();
    let msg = socket.recv().await.unwrap().unwrap();
    let reply: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(reply["result"]["output"], STANDARD.encode(BYTES), "{reply}");
    for msg in [
        json!({"type":"stdout","chunk":"nested read ok"}),
        json!({"type":"exit","code":0}),
    ] {
        socket
            .send(Message::Text(msg.to_string().into()))
            .await
            .unwrap();
    }
}
