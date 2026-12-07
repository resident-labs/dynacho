use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use dyna_accounts_contracts::NativeSessionOwner;
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::agy::AgyVendor;
use crate::events::{TurnProjection, project_update};
use crate::host::{Host, HostError, HostFuture};
use crate::mcp::{McpRegistry, SessionMcpAuth};
use crate::tests::{FakeHost, FakeVendor, spawn_sandbox_test_server};

const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aRX0AAAAASUVORK5CYII=";

struct ImageToolHost {
    inner: FakeHost,
    res: InvokeToolRes,
}

impl Host for ImageToolHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == crate::manifest::TOOLS_SERVICE && method == "invoke" {
            let reply = serde_json::to_value(&self.res).unwrap();
            return Box::pin(async move { Ok(reply) });
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        payload: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit(topic, payload)
    }
}

fn png_attachment() -> ImageAttachment {
    ImageAttachment {
        id: "img_1".to_owned(),
        name: "shot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 68,
        data_base64: PNG_1X1_B64.to_owned(),
    }
}

fn make_auth(vendor: Arc<dyn crate::vendor::AcpVendor>) -> SessionMcpAuth {
    SessionMcpAuth {
        bearer: Some("secret123".to_owned()),
        vendor,
        in_flight: Arc::new(AtomicUsize::new(0)),
        policy_exclusions: Vec::new(),
        discovered_extra_mcp_tools: Vec::new(),
        direct_tool: None,
        owner: Some(NativeSessionOwner {
            provider_id: "test".to_owned(),
            account_id: "acct".to_owned(),
            native_session_id: "native".to_owned(),
        }),
        telemetry: Some(Arc::default()),
        mid_turn: Arc::default(),
    }
}

async fn post_mcp(url: &str, token: &str, body: Value) -> (u16, Value) {
    let resp = wreq::Client::new()
        .post(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let val: Value = serde_json::from_str(&text).unwrap();
    (status, val)
}

fn sample_image_res() -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        output: "x".repeat(9_500),
        summary: "ok".to_owned(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("sandbox".to_owned()),
        run_id: Some("j_img".to_owned()),
        exit_code: Some(0),
        images: vec![png_attachment()],
    }
}

#[tokio::test]
async fn acp_code_exec_image_emits_capped_omission_note_only_and_no_image_bytes() {
    let host = Arc::new(ImageToolHost {
        inner: FakeHost::new(),
        res: sample_image_res(),
    });
    let registry = Arc::new(McpRegistry::default());
    let server = spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&registry)).await;
    let agy: Arc<dyn crate::vendor::AcpVendor> = Arc::new(AgyVendor::new(PathBuf::new(), "hook"));
    let max_bytes = agy.max_tool_result_bytes().unwrap();
    registry.insert("s_omit".to_owned(), make_auth(Arc::clone(&agy)));
    let telemetry = registry.session_telemetry("s_omit").unwrap();
    let url = format!("http://{}/mcp/s_omit/sandbox", server.addr);

    let call_req = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "code_exec", "arguments": { "code": "shot()", "language": "js" } }
    });
    let (status, body) = post_mcp(&url, "secret123", call_req).await;
    assert_eq!(status, 200);
    let content = body["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    let text = content[0]["text"].as_str().unwrap();
    assert!(text.contains("1 tool image omitted") && text.len() <= max_bytes);
    assert!(!body.to_string().contains(PNG_1X1_B64));

    let mut projection =
        TurnProjection::with_mcp(Some(telemetry), FakeVendor::arc("fake-agy", true));
    let call_update = json!({
        "sessionUpdate": "tool_call", "toolCallId": "c1",
        "title": "Run mcp_sandbox_code_exec",
        "rawInput": { "code": "shot()", "language": "js" }
    });
    let done_update = json!({
        "sessionUpdate": "tool_call_update", "toolCallId": "c1",
        "status": "completed", "rawOutput": {}
    });
    project_update(&host.inner, "s_omit", &call_update, &mut projection)
        .await
        .unwrap();
    project_update(&host.inner, "s_omit", &done_update, &mut projection)
        .await
        .unwrap();

    let calls = host.inner.calls.lock().unwrap();
    let result_event = calls
        .iter()
        .find(|(_, method, input)| method == "append_event" && input["kind"] == "tool_result")
        .unwrap();
    let payload = &result_event.2["payload"];
    assert!(!payload.to_string().contains(PNG_1X1_B64));
    assert!(payload["result"].get("images").is_none());
    assert_eq!(payload["run_id"], "j_img");
}
