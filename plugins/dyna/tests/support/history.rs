#![allow(clippy::unwrap_used)]

use std::sync::atomic::Ordering;

use nacho_contracts::exec::CodeModeRunRes;
use nacho_contracts::llm::ToolDef;
use nacho_contracts::session::SessionEvent;
use nacho_contracts::tools::ListToolsRes;
use nacho_tools_core::ToolsCoreNativePlugin;

use super::*;

async fn history_kernel() -> (Kernel, Arc<MemoryStoragePlugin>) {
    let kernel = Kernel::new();
    let storage = Arc::new(MemoryStoragePlugin::default());
    let plugins: Vec<Arc<dyn PluginInstance>> = vec![
        storage.clone(),
        Arc::new(SessionLogNativePlugin::new()),
        Arc::new(ToolsCoreNativePlugin::new()),
        Arc::new(TestOwnerPlugin::default()),
        Arc::new(MockProfilesPlugin),
        Arc::new(support::MockRuntimesPlugin::default()),
        Arc::new(DynaRoomsNativePlugin::new()),
    ];
    for plugin in plugins {
        let _ = kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    (kernel, storage)
}

async fn append(kernel: &Kernel, session_id: &str, kind: &str, payload: Value) -> u64 {
    let event: SessionEvent = call_json(
        kernel,
        services::SESSION,
        "append_event",
        json!({"session_id": session_id, "kind": kind, "payload": payload}),
    )
    .await
    .unwrap();
    event.seq
}

async fn native(
    kernel: &Kernel,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, KernelError> {
    invoke_session_tool(kernel, session_id, "history", arguments).await
}

async fn link(
    kernel: &Kernel,
    ids: (&str, &str),
    arguments: Value,
) -> Result<InvokeToolRes, KernelError> {
    call_json(
        kernel,
        SERVICE_ROOMS,
        "link_tool",
        json!({
            "room_id": ids.0, "session_id": ids.1,
            "payload": {"tool_name": "history", "arguments": arguments}
        }),
    )
    .await
}

fn list_args(after_seq: u64) -> Value {
    json!({"action":"list","after_seq":after_seq,"seq":null,"offset":null})
}

fn read_args(seq: u64, offset: Option<usize>) -> Value {
    json!({"action":"read","after_seq":null,"seq":seq,"offset":offset})
}

fn body(response: &InvokeToolRes) -> Value {
    assert!(response.ok, "{}", response.output);
    assert!(serde_json::to_vec(response).unwrap().len() <= 8 * 1024);
    serde_json::from_str(&response.output).unwrap()
}

fn error_code(error: KernelError, expected: &str) {
    assert!(
        matches!(&error, KernelError::Plugin { code, .. } if code == expected),
        "{error}"
    );
}

#[tokio::test]
async fn registered_native_and_link_definitions_advertise_the_same_contract() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let registered: ListToolsRes = call_json(
        &kernel,
        services::TOOLS,
        "list_defs",
        json!({"host_only": true}),
    )
    .await
    .unwrap();
    let native_def = registered
        .tools
        .into_iter()
        .find(|def| def.name == "history")
        .unwrap();
    let link_defs: Vec<ToolDef> = call_json(
        &kernel,
        SERVICE_ROOMS,
        "link_tool_defs",
        json!({"session_id": root, "room_id": room}),
    )
    .await
    .unwrap();
    let link_def = link_defs
        .into_iter()
        .find(|def| def.name == "history")
        .unwrap();
    assert_eq!(native_def.parameters, link_def.parameters);
    assert_eq!(native_def.parameters["additionalProperties"], false);
    assert_eq!(
        native_def.parameters["required"],
        json!(["action", "after_seq", "seq", "offset"])
    );
    let properties = &native_def.parameters["properties"];
    assert_eq!(properties["action"]["enum"], json!(["list", "read"]));
    for field in ["after_seq", "seq", "offset"] {
        assert_eq!(properties[field]["type"], json!(["integer", "null"]));
    }
    assert!(native_def.description.contains("UTF-8 byte"));
    assert_eq!(native_def.description, link_def.description);
}

#[tokio::test]
async fn registered_native_and_link_tools_read_the_bound_session() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let (_, foreign) = create_room_ids(&kernel).await.unwrap();
    let seq = append(
        &kernel,
        &root,
        "user_message",
        json!({"content":"own request", "images":["hidden image"]}),
    )
    .await;
    assert_eq!(
        seq,
        append(
            &kernel,
            &foreign,
            "user_message",
            json!({"content":"foreign request"})
        )
        .await
    );

    let response: InvokeToolRes = call_json(
        &kernel,
        services::TOOLS,
        "invoke",
        json!({
            "session_id": root, "tool_name": "history", "host_only": true,
            "arguments": {"action":"list", "after_seq":null,"seq":999,"offset":17}
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        body(&response),
        json!({"items":[{"seq":seq,"kind":"user_message"}], "next_after_seq":null})
    );
    let response = link(&kernel, (&room, &root), read_args(seq, None))
        .await
        .unwrap();
    assert_eq!(
        body(&response),
        json!({"seq":seq,"kind":"user_message","text":"own request","next_offset":null})
    );
    let response = native(&kernel, &foreign, read_args(seq, None))
        .await
        .unwrap();
    assert_eq!(body(&response)["text"], "foreign request");
}

#[tokio::test]
async fn strict_schema_read_ignores_the_unused_cursor_from_the_live_call() {
    let (kernel, _) = history_kernel().await;
    let (_, root) = create_room_ids(&kernel).await.unwrap();
    for _ in 0..38 {
        append(&kernel, &root, "context_message", json!({"content":"hidden"})).await;
    }
    let seq = append(&kernel, &root, "assistant_message", json!({"content":"item thirty-nine"})).await;
    assert_eq!(seq, 39);
    let result = native(
        &kernel,
        &root,
        json!({"action":"read","after_seq":34,"seq":39,"offset":0}),
    )
    .await
    .unwrap();
    assert_eq!(body(&result)["text"], "item thirty-nine");
}

#[tokio::test]
async fn history_requires_open_membership_without_changing_other_native_tools() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let (_, foreign) = create_room_ids(&kernel).await.unwrap();
    let args = list_args(0);
    error_code(
        link(&kernel, (&room, &foreign), args.clone())
            .await
            .unwrap_err(),
        "unauthorized",
    );
    error_code(
        native(&kernel, "not-registered", args.clone())
            .await
            .unwrap_err(),
        "session_not_found",
    );

    let child = start_session_id(&kernel, &room, "child", &root, "")
        .await
        .unwrap();
    append(
        &kernel,
        &child,
        "user_message",
        json!({"content":"not recoverable after close"}),
    )
    .await;
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id":room,"session_id":child}),
    )
    .await
    .unwrap();
    error_code(
        native(&kernel, &child, args.clone()).await.unwrap_err(),
        "unauthorized",
    );
    error_code(
        link(&kernel, (&room, &child), args).await.unwrap_err(),
        "unauthorized",
    );
    let response = invoke_session_tool(&kernel, &child, "session", json!({"action":"list"}))
        .await
        .unwrap();
    assert!(response.ok);
}

#[tokio::test]
async fn rejects_invalid_shapes_and_offsets_in_the_service() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let seq = append(
        &kernel,
        &root,
        "assistant_message",
        json!({"content":"é💡"}),
    )
    .await;
    for args in [
        json!({"action":"export","after_seq":0,"seq":null,"offset":null}),
        json!({"after_seq":0,"seq":null,"offset":null}),
        json!({"action":"read","after_seq":null,"seq":null,"offset":null}),
        json!({"action":"read","after_seq":null,"seq":0,"offset":null}),
        json!({"action":"list","after_seq":-1,"seq":null,"offset":null}),
        json!({"action":"read","after_seq":null,"seq":seq,"offset":-1}),
        json!({"action":"read","after_seq":null,"seq":seq,"offset":1.5}),
        json!({"action":"list","after_seq":0,"seq":null,"offset":null,"room_id":room}),
        json!({"action":"read","after_seq":null,"seq":seq,"offset":null,"session_id":root}),
    ] {
        let err = native(&kernel, &root, args).await.unwrap_err();
        let message = err.to_string();
        error_code(err, "invalid_history_args");
        assert!(message.contains(r#""action":"list","after_seq":0,"seq":null,"offset":null"#));
        assert!(message.contains(r#""action":"read","after_seq":null,"seq":1,"offset":0"#));
    }
    for offset in [1, 3, 7, usize::MAX] {
        let args = read_args(seq, Some(offset));
        error_code(
            native(&kernel, &root, args).await.unwrap_err(),
            "invalid_offset",
        );
    }
    let end = native(&kernel, &root, read_args(seq, Some(6)))
        .await
        .unwrap();
    assert_eq!(body(&end)["text"], "");
    assert!(body(&end)["next_offset"].is_null());
}

#[tokio::test]
async fn full_hidden_source_page_advances_and_exact_reads_reject_hidden_sequences_and_gaps() {
    let (kernel, storage) = history_kernel().await;
    let (_, root) = create_room_ids(&kernel).await.unwrap();
    let hidden = [
        "context_message",
        "handoff",
        "system_prompt",
        "checkpoint",
        "images",
    ];
    for kind in hidden.into_iter().cycle().take(63) {
        append(&kernel, &root, kind, json!({"content":"not visible"})).await;
    }
    let activity = append(
        &kernel,
        &root,
        "activity",
        json!({"text":"Job j-sentinel finished · exit 0 · 42s"}),
    )
    .await;
    let gap = append(&kernel, &root, "user_message", json!({"content":"deleted"})).await;
    let seq = append(
        &kernel,
        &root,
        "cancelled",
        json!({"internal":"not visible"}),
    )
    .await;
    storage
        .logs
        .lock()
        .unwrap()
        .get_mut(&format!("session:{root}"))
        .unwrap()
        .retain(|entry| entry.seq != gap);

    let first = native(&kernel, &root, list_args(0)).await.unwrap();
    let cursor = body(&first)["next_after_seq"].as_u64().unwrap();
    assert_eq!(cursor, gap - 1);
    assert_eq!(body(&first)["items"], json!([]));
    let next = native(&kernel, &root, list_args(cursor)).await.unwrap();
    assert_eq!(
        body(&next),
        json!({"items":[{"seq":seq,"kind":"cancelled"}],"next_after_seq":null})
    );
    for hidden_or_absent in (1..=5).chain([activity, gap, seq + 1]) {
        let args = read_args(hidden_or_absent, None);
        error_code(
            native(&kernel, &root, args).await.unwrap_err(),
            "history_not_found",
        );
    }
    let stopped = native(&kernel, &root, read_args(seq, None)).await.unwrap();
    assert_eq!(body(&stopped)["text"], "Stopped.");
}

#[tokio::test]
async fn pages_escaped_multibyte_tool_output_without_skipping_bytes() {
    let (kernel, _) = history_kernel().await;
    let (_, root) = create_room_ids(&kernel).await.unwrap();
    let text = "\u{0000}\u{001f}\t\n\"\\é終💡".repeat(4_000);
    let seq = append(
        &kernel,
        &root,
        "tool_result",
        json!({
            "result":{"output":text,"summary":"tool ran","images":["never return this"]},
            "backend_used":"internal"
        }),
    )
    .await;
    assert_reconstructed_tool_result(&kernel, &root, seq, &text).await;
}

#[tokio::test]
async fn pages_both_codemode_streams_without_exposing_other_result_fields() {
    let (kernel, _) = history_kernel().await;
    let (_, root) = create_room_ids(&kernel).await.unwrap();
    let stdout = "stdout é💡\n".repeat(1_000);
    let stderr = "stderr \u{001f}終\n".repeat(1_000);
    let expected = format!("stdout:\n{stdout}\n\nstderr:\n{stderr}");
    let result = CodeModeRunRes {
        stdout,
        stderr,
        exit_code: 1,
        files_modified: vec!["private-modified-path".to_owned()],
        files_deleted: vec!["private-deleted-path".to_owned()],
        backend_used: "private-backend".to_owned(),
    };
    let seq = append(
        &kernel,
        &root,
        "tool_result",
        json!({"name":"code_exec", "result":result, "internal":"private-metadata"}),
    )
    .await;
    assert_reconstructed_tool_result(&kernel, &root, seq, &expected).await;
}

async fn assert_reconstructed_tool_result(kernel: &Kernel, root: &str, seq: u64, text: &str) {
    let mut offset = 0;
    let mut reconstructed = String::new();
    loop {
        let result = native(kernel, root, read_args(seq, Some(offset)))
            .await
            .unwrap();
        let item = body(&result);
        assert_eq!(item["seq"], seq);
        assert_eq!(item["kind"], "tool_result");
        let chunk = item["text"].as_str().unwrap();
        assert!(!chunk.is_empty());
        reconstructed.push_str(chunk);
        let Some(next) = item["next_offset"].as_u64() else {
            break;
        };
        assert_eq!(next, (offset + chunk.len()) as u64);
        offset = next as usize;
        assert!(text.is_char_boundary(offset));
    }
    assert!(offset > 0);
    assert_eq!(reconstructed, text);
}

#[tokio::test]
async fn visible_events_project_public_text_only() {
    let (kernel, _) = history_kernel().await;
    let (_, root) = create_room_ids(&kernel).await.unwrap();
    let cases = [
        (
            "assistant_message",
            json!({"content":"answer","reasoning":"hidden"}),
            "answer",
        ),
        (
            "error",
            json!({"content":"failed","account_id":"hidden"}),
            "failed",
        ),
        (
            "tool_result",
            json!({"result":{"output":"","summary":"done","backend":"hidden"}}),
            "done",
        ),
        (
            "tool_call",
            json!({"name":"run","arguments":{"cmd":"pwd"},"code":"hidden"}),
            r#"{"arguments":{"cmd":"pwd"},"name":"run"}"#,
        ),
    ];
    for (kind, payload, text) in cases {
        let seq = append(&kernel, &root, kind, payload).await;
        let res = native(&kernel, &root, read_args(seq, None)).await.unwrap();
        let item = body(&res);
        assert_eq!(item["seq"], seq);
        assert_eq!(item["kind"], kind);
        assert!(item["next_offset"].is_null());
        if kind == "tool_call" {
            let arguments: Value = serde_json::from_str(item["text"].as_str().unwrap()).unwrap();
            assert_eq!(arguments, serde_json::from_str::<Value>(text).unwrap());
        } else {
            assert_eq!(item["text"], text);
        }
    }
}

#[tokio::test]
async fn storage_failure_is_not_an_empty_page_or_an_absent_item() {
    let (kernel, storage) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let seq = append(
        &kernel,
        &root,
        "user_message",
        json!({"content":"persisted"}),
    )
    .await;
    storage.fail_log_read.store(true, Ordering::Relaxed);
    let page = native(&kernel, &root, list_args(0)).await.unwrap_err();
    let item = link(&kernel, (&room, &root), read_args(seq, None))
        .await
        .unwrap_err();
    assert!(
        page.to_string().contains("test storage unavailable"),
        "{page}"
    );
    assert!(
        item.to_string().contains("test storage unavailable"),
        "{item}"
    );
}
