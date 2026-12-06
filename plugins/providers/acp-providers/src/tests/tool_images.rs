use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use dyna_accounts_contracts::NativeSessionOwner;
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::agy::AgyVendor;
use crate::events::{TurnProjection, project_update};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::TOOLS_SERVICE;
use crate::mcp::{McpRegistry, SessionMcpAuth};
use crate::tool_telemetry::ToolTelemetry;
use crate::vibe::VibeVendor;

use super::FakeHost;

const JPEG_1X1_B64: &str = "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==";

struct ImageToolHost {
    host: FakeHost,
    reply: Mutex<InvokeToolRes>,
}

impl Host for ImageToolHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if service == TOOLS_SERVICE && method == "invoke" {
                let res = self.reply.lock().unwrap().clone();
                return Ok(serde_json::to_value(res).unwrap());
            }
            self.host.call(service, method, input).await
        })
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.host.emit(topic, data)
    }
}

fn tool_res_with_images(output: &str, images: Vec<ImageAttachment>) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: "done".to_owned(),
        output: output.to_owned(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("sandbox".to_owned()),
        run_id: Some("j_img_1".to_owned()),
        exit_code: Some(0),
        images,
    }
}

fn png_of_len(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    STANDARD.encode(bytes)
}

fn auth_for(
    vendor: Arc<dyn crate::vendor::AcpVendor>,
    telemetry: Arc<ToolTelemetry>,
) -> SessionMcpAuth {
    SessionMcpAuth {
        bearer: Some("tok".to_owned()),
        vendor,
        in_flight: Arc::default(),
        policy_exclusions: Vec::new(),
        discovered_extra_mcp_tools: Vec::new(),
        direct_tool: None,
        owner: Some(NativeSessionOwner {
            provider_id: "p".to_owned(),
            account_id: "a".to_owned(),
            native_session_id: "n".to_owned(),
        }),
        telemetry: Some(telemetry),
    }
}

async fn post_mcp_call(url: &str, code: &str) -> Value {
    let (_, reply) = super::mcp_and_accounts::post_mcp(
        url,
        "tok",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "code_exec", "arguments": { "code": code } }
        }),
    )
    .await;
    reply
}

async fn project_call_and_result(
    host: &FakeHost,
    sid: &str,
    projection: &mut TurnProjection,
    (call_id, code): (&str, &str),
    raw_output: Option<Value>,
) {
    project_update(
        host,
        sid,
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": call_id,
            "title": "Run mcp__sandbox__code_exec",
            "rawInput": { "code": code }
        }),
        projection,
    )
    .await
    .unwrap();
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "status": "completed"
    });
    if let Some(raw) = raw_output {
        update["rawOutput"] = raw;
    }
    project_update(host, sid, &update, projection)
        .await
        .unwrap();
}

fn saved_tool_results(host: &FakeHost) -> Vec<Value> {
    host.session_events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "tool_result")
        .map(|e| e["payload"].clone())
        .collect()
}

#[tokio::test]
async fn acp_mcp_delivers_vision_images_omits_non_vision_and_projects_canonical_gallery() {
    let img = ImageAttachment {
        id: "img_1".to_owned(),
        name: "shot.jpg".to_owned(),
        mime_type: "image/jpg".to_owned(),
        size_bytes: 999,
        data_base64: JPEG_1X1_B64.to_owned(),
    };
    let inner = Arc::new(ImageToolHost {
        host: FakeHost::new(),
        reply: Mutex::new(tool_res_with_images("chart ready", vec![img])),
    });
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&inner), Arc::clone(&registry)).await;

    let agy: Arc<dyn crate::vendor::AcpVendor> = Arc::new(AgyVendor::new(PathBuf::new(), "hook"));
    let agy_tel = Arc::new(ToolTelemetry::default());
    registry.insert("s_agy".to_owned(), auth_for(Arc::clone(&agy), Arc::clone(&agy_tel)));
    let agy_reply = post_mcp_call(&format!("http://{}/mcp/s_agy/sandbox", server.addr), "render()").await;
    let content = agy_reply["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    assert_eq!(content[1]["data"], JPEG_1X1_B64);

    let vibe: Arc<dyn crate::vendor::AcpVendor> = Arc::new(VibeVendor::new(PathBuf::new()));
    let vibe_tel = Arc::new(ToolTelemetry::default());
    registry.insert("s_vibe".to_owned(), auth_for(vibe, vibe_tel));
    let vibe_reply = post_mcp_call(&format!("http://{}/mcp/s_vibe/sandbox", server.addr), "render()").await;
    assert_eq!(vibe_reply["result"]["content"].as_array().unwrap().len(), 1);
    assert!(!vibe_reply.to_string().contains(JPEG_1X1_B64));

    let mut projection = TurnProjection::with_mcp(Some(agy_tel), agy);
    let spoof = json!([{ "type": "image", "data": "VENDOR_SPOOF_B64", "mimeType": "image/png" }]);
    project_call_and_result(&inner.host, "s_agy", &mut projection, ("c1", "render()"), Some(spoof)).await;
    let unmatched = json!([{ "type": "image", "data": "VENDOR_UNMATCHED_B64", "mimeType": "image/png" }]);
    project_call_and_result(&inner.host, "s_agy", &mut projection, ("c2", "other()"), Some(unmatched)).await;

    let results = saved_tool_results(&inner.host);
    assert_eq!(results.len(), 2);
    assert!(results[0].get("images").is_none());
    assert_eq!(results[0]["result"]["output"], "chart ready");
    assert_eq!(results[0]["result"]["images"][0]["mime_type"], "image/jpeg");
    assert_eq!(results[0]["result"]["images"][0]["size_bytes"], 160);
    assert!(results[1]["result"].get("images").is_none());
    assert_eq!(results[1]["result"]["output"], "");
    assert!(!results[1].to_string().contains("VENDOR_UNMATCHED_B64"));
}

#[tokio::test]
async fn acp_pending_gallery_budget_caps_unmatched_entries_without_dropping_mcp_reply() {
    let img = ImageAttachment {
        id: "img_a".to_owned(),
        name: "big.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 2 * 1024 * 1024,
        data_base64: png_of_len(2 * 1024 * 1024),
    };
    let inner = Arc::new(ImageToolHost {
        host: FakeHost::new(),
        reply: Mutex::new(tool_res_with_images("ok", vec![img])),
    });
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&inner), Arc::clone(&registry)).await;

    let agy: Arc<dyn crate::vendor::AcpVendor> = Arc::new(AgyVendor::new(PathBuf::new(), "hook"));
    let tel = Arc::new(ToolTelemetry::default());
    registry.insert("s_cap".to_owned(), auth_for(Arc::clone(&agy), Arc::clone(&tel)));
    let url = format!("http://{}/mcp/s_cap/sandbox", server.addr);

    for idx in 1..=3 {
        let reply = post_mcp_call(&url, &format!("call_{idx}()")).await;
        assert_eq!(reply["result"]["content"].as_array().unwrap().len(), 2);
    }

    let mut projection = TurnProjection::with_mcp(Some(tel), agy);
    for idx in 1..=3 {
        let cid = format!("c{idx}");
        let code = format!("call_{idx}()");
        project_call_and_result(&inner.host, "s_cap", &mut projection, (&cid, &code), None).await;
    }

    let results = saved_tool_results(&inner.host);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["result"]["images"].as_array().map(Vec::len), Some(1));
    assert_eq!(results[1]["result"]["images"].as_array().map(Vec::len), Some(1));
    assert!(results[2]["result"].get("images").is_none());
}
