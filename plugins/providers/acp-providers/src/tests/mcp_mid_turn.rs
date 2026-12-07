use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::NativeSessionOwner;
use nacho_contracts::agent::PreModelMessage;
use nacho_contracts::topics;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::mcp::{McpRegistry, SessionMcpAuth};

struct DrainingHost {
    inner: FakeHost,
    pending: Mutex<Vec<PreModelMessage>>,
    pre_model_steps: Mutex<Vec<(u64, u32)>>,
}

impl DrainingHost {
    fn new() -> Self {
        Self {
            inner: FakeHost::new(),
            pending: Mutex::new(Vec::new()),
            pre_model_steps: Mutex::new(Vec::new()),
        }
    }

    fn push_message(&self, text: &str) {
        self.pending.lock().unwrap().push(PreModelMessage {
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
async fn initialize_negotiates_protocol_version_and_gates_mcp_drain() {
    let (req_v1, neg_v1) = run_init_with_reply(1).await;
    assert_eq!((req_v1, neg_v1), (2, 1));
    let (req_v2, neg_v2) = run_init_with_reply(2).await;
    assert_eq!((req_v2, neg_v2), (2, 2));

    let host = Arc::new(DrainingHost::new());
    let registry = Arc::new(McpRegistry::default());
    registry.insert("s_v2".to_owned(), make_auth());
    let server = spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let url = format!("http://{}/mcp/s_v2/sandbox", server.addr);

    let cancel = Arc::new(AtomicBool::new(false));
    let guard = registry.begin_turn("s_v2", 7, neg_v2 < 2, &cancel);
    assert!(guard.is_none());
    host.push_message("[Dyna] From the owner.\n\nshould stay pending for v2");

    let (status, reply) = post_mcp(
        &url,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "read_file", "arguments": { "path": "a.rs" } }
        }),
    )
    .await;
    assert_eq!(status, 200);
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("should stay pending for v2"));
    assert!(host.pre_model_steps.lock().unwrap().is_empty());
    assert_eq!(host.pending.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn mcp_tool_call_drains_mid_turn_once_and_skips_after_cancel_or_turn_end() {
    let host = Arc::new(DrainingHost::new());
    let registry = Arc::new(McpRegistry::default());
    registry.insert("s_v1".to_owned(), make_auth());
    let server = spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let url = format!("http://{}/mcp/s_v1/sandbox", server.addr);

    let cancel = Arc::new(AtomicBool::new(false));
    let guard = registry.begin_turn("s_v1", 9, true, &cancel).unwrap();
    host.push_message("[Dyna] From the owner.\n\nfirst mid-turn");

    let (_, first) = post_mcp(
        &url,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "read_file", "arguments": { "path": "a.rs" } }
        }),
    )
    .await;
    let first_text = first["result"]["content"][0]["text"].as_str().unwrap();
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

    let (_, second) = post_mcp(
        &url,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "read_file", "arguments": { "path": "b.rs" } }
        }),
    )
    .await;
    let second_text = second["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!second_text.contains("first mid-turn"));
    assert_eq!(*host.pre_model_steps.lock().unwrap(), vec![(9, 1), (9, 2)]);

    cancel.store(true, Ordering::SeqCst);
    host.push_message("[Dyna] From the owner.\n\nsurvives cancel");
    let (_, third) = post_mcp(
        &url,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "read_file", "arguments": { "path": "c.rs" } }
        }),
    )
    .await;
    assert!(!third["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("survives cancel"));
    assert_eq!(host.pending.lock().unwrap().len(), 1);
    assert_eq!(*host.pre_model_steps.lock().unwrap(), vec![(9, 1), (9, 2)]);

    cancel.store(false, Ordering::SeqCst);
    drop(guard);
    let (_, fourth) = post_mcp(
        &url,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "read_file", "arguments": { "path": "d.rs" } }
        }),
    )
    .await;
    assert!(!fourth["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("survives cancel"));
    assert_eq!(host.pending.lock().unwrap().len(), 1);
}
