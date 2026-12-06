use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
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
use crate::tool_telemetry::{Invocation, ToolCallTelemetry, ToolTelemetry};
use crate::vendor::AcpVendor;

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

fn canonical_jpeg(id: &str) -> ImageAttachment {
    ImageAttachment {
        id: id.to_owned(),
        name: "shot.jpg".to_owned(),
        mime_type: "image/jpeg".to_owned(),
        size_bytes: 160,
        data_base64: JPEG_1X1_B64.to_owned(),
    }
}

fn png_of_len(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    STANDARD.encode(bytes)
}

fn auth_for(
    vendor: Arc<dyn AcpVendor>,
    telemetry: Arc<ToolTelemetry>,
    mcp_tool_images_supported: bool,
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
        mcp_tool_images_supported: Arc::new(AtomicBool::new(mcp_tool_images_supported)),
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
async fn acp_route_gating_caps_omission_note_and_keeps_host_gallery_independent() {
    let long_output = "x".repeat(9_500);
    let inner = Arc::new(ImageToolHost {
        host: FakeHost::new(),
        reply: Mutex::new(tool_res_with_images(&long_output, vec![canonical_jpeg("img_1")])),
    });
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&inner), Arc::clone(&registry)).await;

    let agy: Arc<dyn AcpVendor> = Arc::new(AgyVendor::new(PathBuf::new(), "hook"));
    assert!(agy.supports_mcp_tool_images_for_model("gemini-2.5-pro"));
    assert!(!agy.supports_mcp_tool_images_for_model(""));
    assert!(!agy.supports_mcp_tool_images_for_model("unknown-text-model"));

    let tel = Arc::new(ToolTelemetry::default());
    registry.insert("s_agy".to_owned(), auth_for(Arc::clone(&agy), Arc::clone(&tel), false));
    let url = format!("http://{}/mcp/s_agy/sandbox", server.addr);

    let omitted_reply = post_mcp_call(&url, "unknown_route()").await;
    let omitted_content = omitted_reply["result"]["content"].as_array().unwrap();
    assert_eq!(omitted_content.len(), 1);
    let omitted_text = omitted_content[0]["text"].as_str().unwrap();
    assert!(omitted_text.len() <= 9_000, "omission note must stay inside vendor cap");
    assert!(omitted_text.contains("omitted"));
    assert!(!omitted_reply.to_string().contains(JPEG_1X1_B64));

    registry.set_mcp_tool_images_supported("s_agy", agy.supports_mcp_tool_images_for_model("gemini-2.5-pro"));
    let vision_reply = post_mcp_call(&url, "vision_route()").await;
    let vision_content = vision_reply["result"]["content"].as_array().unwrap();
    assert_eq!(vision_content.len(), 2);
    assert_eq!(vision_content[1]["mimeType"], "image/jpeg");
    assert_eq!(vision_content[1]["data"], JPEG_1X1_B64);

    let mut projection = TurnProjection::with_mcp(Some(tel), agy);
    project_call_and_result(&inner.host, "s_agy", &mut projection, ("c_non_vis", "unknown_route()"), None).await;
    let results = saved_tool_results(&inner.host);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["result"]["images"][0]["data_base64"], JPEG_1X1_B64);
}

#[tokio::test]
async fn acp_strips_wrapped_nested_and_conflicting_call_id_vendor_media() {
    let inner = Arc::new(ImageToolHost {
        host: FakeHost::new(),
        reply: Mutex::new(tool_res_with_images("chart ready", vec![canonical_jpeg("img_1")])),
    });
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&inner), Arc::clone(&registry)).await;

    let agy: Arc<dyn AcpVendor> = Arc::new(AgyVendor::new(PathBuf::new(), "hook"));
    let tel = Arc::new(ToolTelemetry::default());
    registry.insert("s_env".to_owned(), auth_for(Arc::clone(&agy), Arc::clone(&tel), true));
    let url = format!("http://{}/mcp/s_env/sandbox", server.addr);

    for code in ["wrapped_only()", "mixed()", "mcp_env()", "nested()", "dup_a()", "dup_b()"] {
        let _ = post_mcp_call(&url, code).await;
    }

    let mut projection = TurnProjection::with_mcp(Some(tel), agy);
    let wrapped_only = json!([{ "type": "content", "content": { "type": "image", "data": "SENTINEL_WRAPPED_ONLY", "mimeType": "image/png" } }]);
    project_call_and_result(&inner.host, "s_env", &mut projection, ("c1", "wrapped_only()"), Some(wrapped_only)).await;

    let mixed = json!([
        { "type": "content", "content": { "type": "text", "text": "vendor text" } },
        { "type": "content", "content": { "type": "image", "data": "SENTINEL_MIXED", "mimeType": "image/png" } }
    ]);
    project_call_and_result(&inner.host, "s_env", &mut projection, ("c2", "mixed()"), Some(mixed)).await;

    let mcp_env = json!({ "content": [{ "type": "image", "data": "SENTINEL_MCP_ENV", "mimeType": "image/png" }] });
    project_call_and_result(&inner.host, "s_env", &mut projection, ("c3", "mcp_env()"), Some(mcp_env)).await;

    let nested = json!({ "output": "kept text", "extra": { "type": "image", "data": "SENTINEL_NESTED", "mimeType": "image/png" } });
    project_call_and_result(&inner.host, "s_env", &mut projection, ("c4", "nested()"), Some(nested)).await;

    for code in ["dup_a()", "dup_b()"] {
        project_update(&inner.host, "s_env", &json!({
            "sessionUpdate": "tool_call", "toolCallId": "c_dup", "title": "Run mcp__sandbox__code_exec", "rawInput": { "code": code }
        }), &mut projection).await.unwrap();
    }
    project_update(&inner.host, "s_env", &json!({
        "sessionUpdate": "tool_call_update", "toolCallId": "c_dup", "status": "completed",
        "rawOutput": [{ "type": "content", "content": { "type": "image", "data": "SENTINEL_DUP", "mimeType": "image/png" } }]
    }), &mut projection).await.unwrap();

    let results = saved_tool_results(&inner.host);
    assert_eq!(results.len(), 5);
    let all_json = serde_json::to_string(&results).unwrap();
    for sentinel in ["SENTINEL_WRAPPED_ONLY", "SENTINEL_MIXED", "SENTINEL_MCP_ENV", "SENTINEL_NESTED", "SENTINEL_DUP"] {
        assert!(!all_json.contains(sentinel), "sentinel leaked: {sentinel}");
    }
    assert_eq!(results[0]["result"]["output"], "chart ready");
    assert_eq!(results[0]["result"]["images"][0]["data_base64"], JPEG_1X1_B64);
    assert_eq!(results[1]["result"]["output"], "vendor text");
    assert_eq!(results[2]["result"]["output"], "chart ready");
    assert_eq!(results[3]["result"]["output"], "kept text");
    assert!(results[4]["result"].get("images").is_none());
}

#[tokio::test]
async fn acp_pending_gallery_budget_and_turn_exit_retire_prevent_late_refill() {
    let img = ImageAttachment {
        id: "img_a".to_owned(),
        name: "big.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 2 * 1024 * 1024,
        data_base64: png_of_len(2 * 1024 * 1024),
    };
    let inner = Arc::new(ImageToolHost {
        host: FakeHost::new(),
        reply: Mutex::new(tool_res_with_images("ok", vec![img.clone()])),
    });
    let registry = Arc::new(McpRegistry::default());
    let server =
        crate::tests::spawn_sandbox_test_server(Arc::clone(&inner), Arc::clone(&registry)).await;

    let agy: Arc<dyn AcpVendor> = Arc::new(AgyVendor::new(PathBuf::new(), "hook"));
    let tel = Arc::new(ToolTelemetry::default());
    registry.insert("s_cap".to_owned(), auth_for(Arc::clone(&agy), Arc::clone(&tel), true));
    let url = format!("http://{}/mcp/s_cap/sandbox", server.addr);

    for idx in 1..=3 {
        let reply = post_mcp_call(&url, &format!("call_{idx}()")).await;
        assert_eq!(reply["result"]["content"].as_array().unwrap().len(), 2);
    }
    assert_eq!(tel.pending_gallery_bytes(), 4 * 1024 * 1024);

    let late_slot = tel.begin(Invocation { name: "code_exec".to_owned(), arguments: json!({ "code": "late()" }) }).unwrap();
    registry.clear_session_telemetry("s_cap", &tel);
    assert_eq!(tel.pending_gallery_bytes(), 0);

    tel.complete(&late_slot, ToolCallTelemetry {
        ok: true, output: Some("late".to_owned()), backend_used: Some("sandbox".to_owned()),
        run_id: None, images: vec![img], duration_ms: 5, mcp_started_at_ms: 1, mcp_finished_at_ms: 6,
    });
    assert_eq!(tel.pending_gallery_bytes(), 0);
    assert!(late_slot.get().unwrap().images.is_empty());
}
