use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::NativeSessionOwner;
use nacho_contracts::agent::PreModelMessage;
use nacho_contracts::topics;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

use super::*;
use crate::mcp::{McpRegistry, SessionMcpAuth};

struct DrainingHost {
    inner: FakeHost,
    pending: Mutex<Vec<PreModelMessage>>,
    pre_model_steps: Mutex<Vec<(u64, u32)>>,
    attachment_order: Mutex<Vec<String>>,
    hold_path: Option<String>,
    entered: Notify,
    release: Notify,
}

impl DrainingHost {
    fn new() -> Self {
        Self::with_hold(None)
    }

    fn with_hold(hold_path: Option<&str>) -> Self {
        Self {
            inner: FakeHost::new(),
            pending: Mutex::new(Vec::new()),
            pre_model_steps: Mutex::new(Vec::new()),
            attachment_order: Mutex::default(),
            hold_path: hold_path.map(str::to_owned),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }

    fn push_message(&self, text: &str) {
        self.pending.lock().unwrap().push(PreModelMessage {
            continuation: Default::default(),
            content: text.to_owned(),
            images: Vec::new(),
            attachments: Vec::new(),
            visible: true,
            expire_on_compact: false,
        });
    }
}

impl Host for DrainingHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == nacho_contracts::services::FILE_STORE && method == "resolve_for_session" {
            assert_eq!(input, json!({"id":"att_doc","session_id":"s_v1"}));
            self.attachment_order.lock().unwrap().push("resolve".into());
            return Box::pin(async { Ok(json!({"name":"doc.txt","mime_type":"text/plain","size_bytes":7,"session_path":".attachments/att_doc/doc.txt"})) });
        }
        if service == TOOLS_SERVICE && method == "invoke" {
            self.attachment_order.lock().unwrap().push(input["arguments"]["path"].as_str().unwrap().into());
        }
        if service == TOOLS_SERVICE
            && method == "invoke"
            && self
                .hold_path
                .as_deref()
                .is_some_and(|p| input["arguments"]["path"].as_str() == Some(p))
        {
            return Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                self.inner.call(service, method, input).await
            });
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        if topic == topics::AGENT_PRE_MODEL {
            let turn_id = data["turn_id"].as_u64().unwrap_or(0);
            let step = data["step"].as_u64().unwrap_or(0) as u32;
            self.pre_model_steps.lock().unwrap().push((turn_id, step));
            let mut out = data;
            let drained = std::mem::take(&mut *self.pending.lock().unwrap());
            if let Some(msgs) = out.get_mut("messages").and_then(Value::as_array_mut) {
                msgs.extend(drained.into_iter().map(|m| encode(&m).unwrap()));
            }
            return Box::pin(async move { Ok(out) });
        }
        self.inner.emit(topic, data)
    }
}

fn make_auth() -> SessionMcpAuth {
    SessionMcpAuth {
        bearer: Some("secret123".to_owned()),
        vendor: FakeVendor::arc("fake-agy", false),
        in_flight: Arc::new(AtomicUsize::new(0)),
        policy_exclusions: Vec::new(),
        discovered_extra_mcp_tools: Vec::new(),
        direct_tool: None,
        owner: Some(NativeSessionOwner {
            provider_id: "fake-agy".to_owned(),
            account_id: "acct".to_owned(),
            native_session_id: "native".to_owned(),
        }),
        telemetry: Some(Arc::default()),
        mid_turn: Arc::default(),
    }
}

async fn post_mcp(url: &str, body: Value) -> (u16, Value) {
    let resp = wreq::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .header("authorization", "Bearer secret123")
        .body(serde_json::to_vec(&body).unwrap())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let json = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
    (status, json)
}

async fn call_read(url: &str, id: u64, path: &str) -> String {
    let (status, reply) = post_mcp(
        url,
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "read_file", "arguments": { "path": path } }
        }),
    )
    .await;
    assert_eq!(status, 200);
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn run_init_with_reply(reply_version: u64) -> (u64, u64) {
    let (client_in, server_out) = tokio::io::duplex(4096);
    let (server_in, client_out) = tokio::io::duplex(4096);
    let seen_requested = Arc::new(Mutex::new(None));
    let seen_clone = Arc::clone(&seen_requested);
    tokio::spawn(async move {
        let mut lines = BufReader::new(server_in).lines();
        let mut writer = server_out;
        if let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            *seen_clone.lock().unwrap() = msg["params"]["protocolVersion"].as_u64();
            let reply = json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": { "protocolVersion": reply_version },
            });
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            let _ = writer.write_all(&bytes).await;
            let _ = writer.flush().await;
        }
    });
    let client = AcpClient::from_io(client_in, client_out);
    client.initialize().await.unwrap();
    let requested = seen_requested.lock().unwrap().unwrap();
    (requested, client.negotiated_protocol_version())
}

#[tokio::test]
async fn initialize_offers_v1_and_records_cli_protocol_version() {
    let (req_v1, neg_v1) = run_init_with_reply(1).await;
    assert_eq!((req_v1, neg_v1), (1, 1));
    let (req_v2, neg_v2) = run_init_with_reply(2).await;
    assert_eq!((req_v2, neg_v2), (1, 2));
}

#[tokio::test]
async fn mcp_tool_call_drains_mid_turn_once_without_polluting_telemetry() {
    let host = Arc::new(DrainingHost::new());
    let registry = Arc::new(McpRegistry::default());
    registry.insert("s_v1".to_owned(), make_auth());
    let server = spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let url = format!("http://{}/mcp/s_v1/sandbox", server.addr);

    let cancel = Arc::new(AtomicBool::new(false));
    let _guard = registry.begin_turn("s_v1", 9, &cancel).unwrap();
    host.push_message("[Dyna] From the owner.\n\nfirst mid-turn");

    host.pending.lock().unwrap()[0].attachments.push(nacho_contracts::file_store::AttachmentRef {
        id: "att_doc".into(), name: "doc.txt".into(), mime_type: "text/plain".into(), size_bytes: 7,
    });
    let first_text = call_read(&url, 1, "a.rs").await;
    let path = ".attachments/att_doc/doc.txt";
    assert!(first_text.contains(path));
    assert!(first_text.contains("[New Dyna messages received while this tool ran]"));
    assert!(first_text.contains("first mid-turn"));
    let telemetry = registry
        .session_telemetry("s_v1")
        .unwrap()
        .take(
            crate::tool_telemetry::Invocation {
                name: "read_file".to_owned(),
                arguments: json!({ "path": "a.rs" }),
            },
            true,
        )
        .unwrap();
    assert!(!telemetry.output.unwrap().contains("first mid-turn"));

    let second_text = call_read(&url, 2, path).await;
    assert_eq!(*host.attachment_order.lock().unwrap(), ["a.rs", "resolve", path]);
    assert!(!second_text.contains("first mid-turn"));
    assert_eq!(*host.pre_model_steps.lock().unwrap(), vec![(9, 1), (9, 2)]);
}

#[tokio::test]
async fn mcp_tool_call_skips_mid_turn_drain_after_cancel_or_turn_end() {
    let host = Arc::new(DrainingHost::new());
    let registry = Arc::new(McpRegistry::default());
    registry.insert("s_cancel".to_owned(), make_auth());
    let server = spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let url = format!("http://{}/mcp/s_cancel/sandbox", server.addr);

    let cancel = Arc::new(AtomicBool::new(true));
    let guard = registry.begin_turn("s_cancel", 10, &cancel).unwrap();
    host.push_message("[Dyna] From the owner.\n\nsurvives cancel");

    let cancelled_text = call_read(&url, 1, "c.rs").await;
    assert!(!cancelled_text.contains("survives cancel"));
    assert_eq!(host.pending.lock().unwrap().len(), 1);
    assert!(host.pre_model_steps.lock().unwrap().is_empty());

    drop(guard);
    cancel.store(false, Ordering::SeqCst);
    let after_end = call_read(&url, 2, "d.rs").await;
    assert!(!after_end.contains("survives cancel"));
    assert_eq!(host.pending.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stale_tool_call_from_turn_a_cannot_drain_turn_b_message() {
    let host = Arc::new(DrainingHost::with_hold(Some("hold.rs")));
    let registry = Arc::new(McpRegistry::default());
    registry.insert("s_ab".to_owned(), make_auth());
    let server = spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let url = format!("http://{}/mcp/s_ab/sandbox", server.addr);

    let cancel = Arc::new(AtomicBool::new(false));
    let guard_a = registry.begin_turn("s_ab", 1, &cancel).unwrap();
    let (stale_text, turn_b_text) = tokio::join!(call_read(&url, 1, "hold.rs"), async {
        host.entered.notified().await;
        drop(guard_a);
        let _guard_b = registry.begin_turn("s_ab", 2, &cancel).unwrap();
        host.push_message("[Dyna] From the owner.\n\nfor turn B");
        host.release.notify_one();
        tokio::task::yield_now().await;
        call_read(&url, 2, "next.rs").await
    });
    assert!(!stale_text.contains("for turn B"));
    assert!(turn_b_text.contains("for turn B"));
    assert_eq!(*host.pre_model_steps.lock().unwrap(), vec![(2, 1)]);
}
