use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use nacho_contracts::{services, topics};
use nacho_kernel::KernelError;

mod worker;
use worker::{CAPS, SERVICE, Worker};

const BYTES: &[u8] = b"\x00\xff\xc5\nend";
const ROOMS: &str = "service.dyna_rooms";

struct Fixture {
    host: DynachoHost,
    room: String,
    sid: String,
    worker: Arc<Worker>,
    server: tokio::task::JoinHandle<()>,
}

async fn call(host: &DynachoHost, service: &str, method: &str, body: Value) -> Value {
    host.kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap_or_else(|e| panic!("{service}.{method}: {e}"))
        .parse_json()
        .unwrap()
}

impl Fixture {
    async fn new(enabled: bool) -> Self {
        let mut config = PluginsConfig::default();
        config.rooms.deliver_workspace_attachments = enabled;
        let host = DynachoHost::boot_in_memory(&config, false).await.unwrap();
        let router = build_router(&host, Some("top-secret".into()));
        create_smoke_profile(&router).await;
        let room = call(
            &host,
            ROOMS,
            "create_room",
            json!({"name":"delivery","root_profile":"smoke"}),
        )
        .await;
        let sid = room["root_session"]["id"].as_str().unwrap().to_owned();
        let room = room["room"]["id"].as_str().unwrap().to_owned();
        let worker = Arc::new(Worker::default());
        let (url, server) = worker.start().await;
        call(&host, services::STORAGE,"kv_put",json!({"namespace":"runtime_cf","key":"config","value":{"account":"test","worker_url":url}})).await;
        call(&host, services::STORAGE,"kv_put",json!({"namespace":"dyna_rooms_sess","key":format!("sess:{sid}"),"value":{"active_turn":{"turn_id":"test-turn","started_at_ms":1}}})).await;
        Self {
            host,
            room,
            sid,
            worker,
            server,
        }
    }

    async fn register(&self) {
        call(&self.host,services::COMPUTE,"register",json!({"provider":{"id":"cloudflare","plugin_id":"nacho.runtime.cloudflare","service":SERVICE,"label":"test","description":"fixture","tier":"container","priority":1,"admission":"open","capabilities":CAPS}})).await;
    }

    async fn claim(&self, names: &[&str]) -> Vec<String> {
        let mut refs = vec![];
        for name in names {
            refs.push(call(&self.host, services::FILE_STORE,"put",json!({"scope_id":self.room,"name":name,"mime_type":"application/octet-stream","bytes_base64":STANDARD.encode(BYTES)})).await);
        }
        call(
            &self.host,
            ROOMS,
            "owner_dm",
            json!({"room_id":self.room,"session_id":self.sid,"attachments":refs}),
        )
        .await;
        let claimed: Value = self
            .host
            .kernel
            .emit(
                topics::AGENT_PRE_MODEL,
                Payload::json(&json!({"session_id":self.sid,"turn_id":1,"step":1,"messages":[]}))
                    .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        for file in &refs {
            assert!(
                claimed["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|m| m["attachments"].as_array().into_iter().flatten())
                    .any(|a| a["id"] == file["id"]),
                "{claimed}"
            );
        }
        refs.into_iter()
            .map(|file| file["id"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn path(&self, id: &str) -> Option<String> {
        let res = call(
            &self.host,
            services::FILE_STORE,
            "resolve_for_session",
            json!({"id":id,"session_id":self.sid}),
        )
        .await;
        res["session_path"].as_str().map(str::to_owned)
    }

    async fn offer(&self) -> String {
        let ids = self.claim(&["sample data.bin"]).await;
        let path = self.path(&ids[0]).await.unwrap();
        assert_eq!(path, format!(".attachments/{}/sample_data.bin", ids[0]));
        assert!(self.worker.events().is_empty());
        path
    }

    async fn tool(&self, name: &str, args: Value) -> Result<Value, KernelError> {
        self.host
            .kernel
            .call_service(
                services::TOOLS,
                "invoke",
                Payload::json(&json!({"session_id":self.sid,"tool_name":name,"arguments":args}))
                    .unwrap(),
            )
            .await?
            .parse_json()
    }

    async fn finish(self) {
        self.host.shutdown().await;
        self.server.abort();
    }
}

#[tokio::test]
async fn cold_direct_read_stages_once_before_the_first_workspace_tool() {
    let f = Fixture::new(true).await;
    f.register().await;
    let path = f.offer().await;
    call(
        &f.host,
        services::TOOLS,
        "list_defs",
        json!({"session_id":f.sid}),
    )
    .await;
    assert_eq!(f.worker.events(), ["capacity"]);
    let read = || f.tool("read_file", json!({"path":path}));
    assert_eq!(read().await.unwrap()["output"], STANDARD.encode(BYTES));
    assert_eq!(
        f.worker.events(),
        ["capacity", "capacity", "ensure", "import", "invoke_tool"]
    );
    let ensured = f.worker.ensured.lock().unwrap()[0].clone();
    assert_eq!(ensured["min_tier"], "container");
    assert_eq!(ensured["required_capabilities"], json!(["workspace_files"]));
    f.worker
        .files
        .lock()
        .unwrap()
        .insert(path.clone(), b"edit".to_vec());
    assert_eq!(read().await.unwrap()["output"], STANDARD.encode(b"edit"));
    call(
        &f.host,
        services::COMPUTE,
        "clear",
        json!({"session_id":f.sid}),
    )
    .await;
    assert_eq!(read().await.unwrap()["output"], "absent");
    assert_eq!(
        f.worker.events().iter().filter(|e| *e == "import").count(),
        1
    );
    f.finish().await;
}

#[tokio::test]
async fn unsupported_or_disabled_resolves_metadata_and_no_files_does_not_raise_tier() {
    for enabled in [false, true] {
        let f = Fixture::new(enabled).await;
        let ids = f.claim(&["sample.bin"]).await;
        assert_eq!(f.path(&ids[0]).await, None);
        f.register().await;
        if !enabled {
            assert_eq!(f.path(&ids[0]).await, None);
        }
        assert!(f.worker.events().is_empty());
        let res = f.tool("read_file", json!({"path":"other"})).await.unwrap();
        assert_eq!(res["output"], "absent");
        assert_eq!(f.worker.events(), ["capacity", "ensure", "invoke_tool"]);
        assert_ne!(f.worker.ensured.lock().unwrap()[0]["min_tier"], "container");
        f.finish().await;
    }
}

#[tokio::test]
async fn admission_failure_keeps_the_batch_and_import_failure_stops_only_this_dispatch() {
    let f = Fixture::new(true).await;
    f.register().await;
    let path = f.offer().await;
    let read = || f.tool("read_file", json!({"path":path}));
    *f.worker.ensure_patch.lock().unwrap() = json!({"workspace_id":null});
    let result = format!("{:?}", read().await);
    assert!(result.contains("still pending"), "{result}");
    assert_eq!(f.worker.events(), ["capacity", "ensure"]);
    *f.worker.ensure_error.lock().unwrap() = Some("private_unknown_error");
    let failure = format!("{:?}", read().await);
    assert!(failure.contains("still pending"));
    assert!(!failure.contains("private"));
    *f.worker.ensure_error.lock().unwrap() = Some("workspace_lost_unexpectedly");
    let loss = format!("{:?}", read().await);
    assert!(
        loss.contains("Uncommitted work in compute is gone"),
        "{loss}"
    );
    assert!(!loss.contains("private"));
    *f.worker.ensure_error.lock().unwrap() = None;
    *f.worker.ensure_patch.lock().unwrap() = Value::Null;
    f.worker
        .files
        .lock()
        .unwrap()
        .insert(path.clone(), b"existing".to_vec());
    let conflict = format!("{:?}", read().await);
    assert!(
        conflict.contains("conflicting destination(s) preserved"),
        "{conflict}"
    );
    assert_eq!(
        f.worker.events(),
        ["capacity", "ensure", "ensure", "ensure", "ensure", "import"]
    );
    assert_eq!(
        read().await.unwrap()["output"],
        STANDARD.encode(b"existing")
    );
    f.finish().await;
}

#[tokio::test]
async fn pending_attachment_preserves_jobs_workspace_loss_warning_until_next_tool() {
    let f = Fixture::new(true).await;
    f.register().await;
    let path = f.offer().await;
    *f.worker.ensure_error.lock().unwrap() = Some("workspace_lost_unexpectedly");
    let res = f
        .tool(
            "run_command",
            json!({"command":format!("base64 {path}"),"description":"check bytes"}),
        )
        .await
        .unwrap();
    assert_eq!(res["ok"], false, "{res}");
    let warning = res["output"].as_str().unwrap();
    assert!(
        warning.contains("Uncommitted work in compute is gone"),
        "{res}"
    );
    assert!(warning.contains("next call will re-hydrate"), "{res}");
    assert!(!res.to_string().contains("private diagnostic"));
    assert_eq!(f.worker.events(), ["capacity", "ensure"]);

    *f.worker.ensure_error.lock().unwrap() = None;
    let next = f.tool("read_file", json!({"path":path})).await.unwrap();
    assert_eq!(next["output"], STANDARD.encode(BYTES));
    assert_eq!(
        f.worker.events(),
        ["capacity", "ensure", "ensure", "import", "invoke_tool"]
    );
    f.finish().await;
}

#[tokio::test]
async fn native_import_errors_retire_the_batch_without_leaking_provider_diagnostics() {
    for (code, imports) in [("unrecognized_private_error", 1), ("invalid_path", 2)] {
        let f = Fixture::new(true).await;
        f.register().await;
        let ids = f.claim(&["a.bin", "b.bin"]).await;
        for id in &ids {
            assert!(f.path(id).await.is_some());
        }
        *f.worker.import_error.lock().unwrap() = Some(code);
        let read = || f.tool("read_file", json!({"path":"unrelated"}));
        let failed = format!("{:?}", read().await);
        assert!(failed.contains("2 attachment(s) not delivered"), "{failed}");
        assert!(!failed.contains("private"));
        let events = f.worker.events();
        assert_eq!(events.iter().filter(|e| *e == "import").count(), imports);
        assert!(!events.contains(&"invoke_tool".into()));
        assert_eq!(read().await.unwrap()["output"], "absent");
        f.finish().await;
    }
}

#[tokio::test]
async fn first_shell_or_boxed_js_tool_waits_for_binary_import_and_nested_read_does_not_repeat_it() {
    for tool in ["run_command", "code_exec"] {
        let f = Fixture::new(true).await;
        f.register().await;
        let path = f.offer().await;
        let args = if tool == "code_exec" {
            json!({"language":"js","description":"nested read","code":format!("return await tools.read_file({{path: '{path}'}});")})
        } else {
            json!({"command":format!("base64 {path}"),"description":"check bytes"})
        };
        let res = f.tool(tool, args).await.unwrap();
        let events = f.worker.events();
        assert_eq!(res["ok"], true, "{res} {events:?}");
        assert_eq!(&events[..3], ["capacity", "ensure", "import"]);
        assert_eq!(f.worker.files.lock().unwrap()[&path], BYTES);
        assert_eq!(events.iter().filter(|e| *e == "import").count(), 1);
        assert!(events.contains(&"invoke_tool".into()), "{events:?}");
        if tool == "run_command" {
            assert!(
                res["output"]
                    .as_str()
                    .unwrap()
                    .contains(&STANDARD.encode(BYTES)),
                "{res}"
            );
        } else {
            assert!(
                res["output"].as_str().unwrap().contains("nested read ok"),
                "{res}"
            );
        }
        f.finish().await;
    }
}

#[tokio::test]
async fn denied_direct_tool_does_not_admit_or_import() {
    let f = Fixture::new(true).await;
    f.register().await;
    let path = f.offer().await;
    call(
        &f.host,
        services::TOOLS,
        "set_session_tool_mode",
        json!({"session_id":f.sid,"mode":"codemode_only"}),
    )
    .await;
    let refused = f.tool("read_file", json!({"path":path})).await.unwrap();
    assert_eq!(refused["ok"], false);
    assert!(f.worker.events().is_empty());
    f.finish().await;
}

#[tokio::test]
async fn identical_existing_bytes_are_accepted_once() {
    let f = Fixture::new(true).await;
    f.register().await;
    let path = f.offer().await;
    f.worker
        .files
        .lock()
        .unwrap()
        .insert(path.clone(), BYTES.to_vec());
    assert_eq!(
        f.tool("read_file", json!({"path":path})).await.unwrap()["output"],
        STANDARD.encode(BYTES)
    );
    f.worker.files.lock().unwrap().remove(&path);
    assert_eq!(
        f.tool("read_file", json!({"path":path})).await.unwrap()["output"],
        "absent"
    );
    assert_eq!(
        f.worker.events().iter().filter(|e| *e == "import").count(),
        1
    );
    f.finish().await;
}
