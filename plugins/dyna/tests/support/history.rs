#![allow(clippy::unwrap_used)]

use std::sync::atomic::Ordering;

use nacho_contracts::exec::CodeModeRunRes;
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

async fn direct(
    kernel: &Kernel,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, KernelError> {
    call_json(
        kernel,
        SERVICE_ROOMS,
        "invoke_tool",
        json!({
            "session_id": session_id,
            "tool_name": "history",
            "arguments": arguments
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
async fn registered_native_definition_advertises_history_contract() {
    let (kernel, _) = history_kernel().await;
    let (_, _) = create_room_ids(&kernel).await.unwrap();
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
    assert_eq!(properties["source"]["type"], json!(["string", "null"]));
    assert_eq!(properties["mode"]["type"], json!(["string", "null"]));
    assert_eq!(properties["limit"]["type"], json!(["integer", "null"]));
    assert!(native_def.description.contains("UTF-8 byte"));
}

#[tokio::test]
async fn registered_native_and_direct_tools_read_the_bound_session() {
    let (kernel, _) = history_kernel().await;
    let (_, root) = create_room_ids(&kernel).await.unwrap();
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
    let response = direct(&kernel, &root, read_args(seq, None)).await.unwrap();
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
    let args = list_args(0);
    error_code(
        direct(&kernel, "not-registered", args.clone())
            .await
            .unwrap_err(),
        "session_not_found",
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
        direct(&kernel, &child, args).await.unwrap_err(),
        "unauthorized",
    );
    error_code(
        invoke_session_tool(&kernel, &child, "session", json!({"action":"list"}))
            .await
            .unwrap_err(),
        "unauthorized",
    );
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
    let (_, root) = create_room_ids(&kernel).await.unwrap();
    let seq = append(
        &kernel,
        &root,
        "user_message",
        json!({"content":"persisted"}),
    )
    .await;
    storage.fail_log_read.store(true, Ordering::Relaxed);
    let page = native(&kernel, &root, list_args(0)).await.unwrap_err();
    let item = direct(&kernel, &root, read_args(seq, None))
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

async fn feed_post(kernel: &Kernel, room: &str, surface: &str, home: Value, text: &str) -> u64 {
    let res: Value = call_json(
        kernel,
        services::STORAGE,
        "log_append",
        json!({"stream": format!("dyna.room.{room}.feed"), "data": {
            "id": format!("evt-{}", text.chars().take(8).collect::<String>()),
            "seq": 0,
            "from": {"kind": "owner"},
            "surface": surface,
            "post": {
                "text": text, "home": home, "context": "private context",
                "hook": "private hook", "mentions": [{"kind": "engine"}]
            },
            "created_at_ms": 1700,
            "deliveries": [{
                "to": {"kind": "owner"}, "surface": "dm", "reply": {"kind": "none"},
                "wake": true, "why": "private delivery"
            }]
        }}),
    )
    .await
    .unwrap();
    res["seq"].as_u64().unwrap()
}

async fn public_post(kernel: &Kernel, room: &str, text: &str) -> u64 {
    feed_post(kernel, room, "feed", json!({"kind": "feed"}), text).await
}

async fn private_post(kernel: &Kernel, room: &str, text: &str) -> u64 {
    feed_post(
        kernel,
        room,
        "dm",
        json!({"kind": "dm", "session": "x"}),
        text,
    )
    .await
}

fn feed_args(mode: &str, seq: u64, limit: Option<usize>) -> Value {
    json!({
        "action": "read", "source": "room_feed", "mode": mode, "seq": seq,
        "limit": limit, "after_seq": null, "offset": null
    })
}

fn texts(response: &InvokeToolRes) -> Vec<String> {
    body(response)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap().to_owned())
        .collect()
}

struct Seeded {
    kernel: Kernel,
    root: String,
    foreign: String,
    ids: [u64; 5],
}

async fn seeded() -> Seeded {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let (foreign_room, foreign) = create_room_ids(&kernel).await.unwrap();
    let a = public_post(&kernel, &room, "a").await;
    let hidden = private_post(&kernel, &room, "dm-secret").await;
    let b = public_post(&kernel, &room, "b").await;
    let card = feed_post(&kernel, &room, "card", json!({"kind": "feed"}), "card").await;
    let c = public_post(&kernel, &room, "c").await;
    let discord = feed_post(
        &kernel,
        &room,
        "feed",
        json!({"kind": "discord", "channel": "z"}),
        "d",
    )
    .await;
    assert_eq!(a, public_post(&kernel, &foreign_room, "foreign").await);
    assert!(card > hidden && discord > c);

    Seeded { kernel, root, foreign, ids: [a, hidden, b, c, discord] }
}

#[tokio::test]
async fn room_feed_ranges_follow_seq_and_skip_private_posts() {
    let Seeded { kernel, root, ids: [_, hidden, b, c, _], .. } = seeded().await;
    let around = native(&kernel, &root, feed_args("around", b, Some(3)))
        .await
        .unwrap();
    assert_eq!(texts(&around), ["a", "b", "card"]);
    assert_eq!(body(&around)["prev_before_seq"], Value::Null);
    let around = direct(&kernel, &root, feed_args("around", hidden, Some(3)))
        .await
        .unwrap();
    assert_eq!(texts(&around), ["a", "b"]);
    let before = native(&kernel, &root, feed_args("before", c, Some(2)))
        .await
        .unwrap();
    assert_eq!(texts(&before), ["b", "card"]);
    assert_eq!(body(&before)["prev_before_seq"], b);
    let after = native(&kernel, &root, feed_args("after", 0, Some(10)))
        .await
        .unwrap();
    assert_eq!(texts(&after), ["a", "b", "card", "c"]);
    assert_eq!(body(&after)["next_after_seq"], Value::Null);
}

#[tokio::test]
async fn room_feed_items_expose_only_public_fields_in_the_calling_room() {
    let Seeded { kernel, root, foreign, ids: [a, hidden, b, _, discord] } = seeded().await;
    let after = native(&kernel, &root, feed_args("after", 0, Some(10))).await.unwrap();
    let item = &body(&after)["items"][0];
    assert_eq!(
        item,
        &json!({
            "seq": a, "id": "evt-a", "from": "owner", "created_at_ms": 1700,
            "text": "a"
        })
    );
    let exact = native(&kernel, &root, feed_args("seq", b, None))
        .await
        .unwrap();
    assert_eq!(
        body(&exact),
        json!({
            "seq": b, "id": "evt-b", "from": "owner", "created_at_ms": 1700,
            "text": "b", "next_offset": null
        })
    );
    let foreign_read = native(&kernel, &foreign, feed_args("seq", a, None))
        .await
        .unwrap();
    assert_eq!(body(&foreign_read)["text"], "foreign");
    for seq in [hidden, discord, discord + 9] {
        error_code(
            native(&kernel, &root, feed_args("seq", seq, None))
                .await
                .unwrap_err(),
            "history_not_found",
        );
    }
    let all = format!("{:?}", body(&after));
    for leak in ["dm-secret", "private", "deliveries", "foreign"] {
        assert!(!all.contains(leak), "{leak}");
    }
}

#[tokio::test]
async fn room_feed_cursors_walk_every_public_post_once_across_private_gaps_and_size_caps() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let mut expected = Vec::new();
    for index in 0..30 {
        let text = format!("{index}-{}", "é".repeat(300));
        expected.push(public_post(&kernel, &room, &text).await);
        if index % 10 == 4 {
            for _ in 0..700 {
                private_post(&kernel, &room, "dm").await;
            }
        }
    }
    let mut forward = Vec::new();
    let mut cursor = 0;
    loop {
        let page = native(&kernel, &root, feed_args("after", cursor, Some(20)))
            .await
            .unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= 8 * 1024);
        let page = body(&page);
        forward.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["seq"].as_u64().unwrap()),
        );
        let Some(next) = page["next_after_seq"].as_u64() else {
            break;
        };
        assert!(next > cursor);
        cursor = next;
    }
    assert_eq!(forward, expected);

    let mut backward = Vec::new();
    let mut cursor = expected.last().unwrap() + 1;
    loop {
        let page = native(&kernel, &root, feed_args("before", cursor, Some(20)))
            .await
            .unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= 8 * 1024);
        let page = body(&page);
        let mut seqs: Vec<u64> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["seq"].as_u64().unwrap())
            .collect();
        seqs.append(&mut backward);
        backward = seqs;
        let Some(prev) = page["prev_before_seq"].as_u64() else {
            break;
        };
        assert!(prev < cursor);
        cursor = prev;
    }
    assert_eq!(backward, expected);
}

#[tokio::test]
async fn room_feed_exact_reads_page_long_text_and_truncate_range_items() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let text = "終é".repeat(5_000);
    let seq = public_post(&kernel, &room, &text).await;
    let range = native(&kernel, &root, feed_args("around", seq, Some(1)))
        .await
        .unwrap();
    let item = &body(&range)["items"][0];
    assert_eq!(item["text"], &text[..text.floor_char_boundary(512)]);
    let mut offset = 0;
    let mut rebuilt = String::new();
    loop {
        let mut args = feed_args("seq", seq, None);
        args["offset"] = json!(offset);
        let response = native(&kernel, &root, args).await.unwrap();
        assert!(serde_json::to_vec(&response).unwrap().len() <= 8 * 1024);
        let item = body(&response);
        rebuilt.push_str(item["text"].as_str().unwrap());
        let Some(next) = item["next_offset"].as_u64() else {
            break;
        };
        offset = next as usize;
    }
    assert_eq!(rebuilt, text);
}

#[tokio::test]
async fn room_feed_arguments_are_strict_and_session_reads_are_unchanged() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let seq = public_post(&kernel, &room, "a").await;
    let event = append(&kernel, &root, "user_message", json!({"content": "own"})).await;
    let mut bad = vec![
        json!({"action": "list", "source": "room_feed", "after_seq": 0, "seq": null, "offset": null}),
        feed_args("around", 0, Some(3)),
        feed_args("before", seq, Some(0)),
        feed_args("before", seq, Some(21)),
        json!({"action":"read","source":"room_feed","mode":"before","seq":seq,"limit":3,"offset":2,"after_seq":null}),
        json!({"action":"read","source":"session","mode":"after","seq":event,"limit":3,"offset":null,"after_seq":null}),
        json!({"action":"read","source":null,"mode":null,"limit":3,"seq":event,"offset":null,"after_seq":null}),
    ];
    for field in ["room_id", "session_id", "room"] {
        let mut args = feed_args("seq", seq, None);
        args[field] = json!("other");
        bad.push(args);
    }
    for args in bad {
        let err = native(&kernel, &root, args.clone()).await.unwrap_err();
        assert!(err.to_string().contains("invalid_"), "{args}: {err}");
    }
    let same = native(&kernel, &root, read_args(event, None))
        .await
        .unwrap();
    assert_eq!(body(&same)["text"], "own");
    let nulls = json!({
        "action":"read","after_seq":null,"seq":event,"offset":null,
        "source":null,"mode":null,"limit":null
    });
    let session = native(&kernel, &root, nulls).await.unwrap();
    assert_eq!(body(&session)["text"], "own");
    let session = json!({
        "action":"read","after_seq":null,"seq":event,"offset":null,
        "source":"session","mode":null,"limit":null
    });
    assert_eq!(
        body(&native(&kernel, &root, session).await.unwrap())["text"],
        "own"
    );
}

#[tokio::test]
async fn room_feed_oversized_metadata_is_bounded_so_every_post_fits_and_pages_advance() {
    let (kernel, storage) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let mentions: Vec<Value> = (0..2_000)
        .map(|_| json!({"kind": "service", "name": "n".repeat(300)}))
        .collect();
    let seq = public_post(&kernel, &room, "big").await;
    {
        let mut logs = storage.logs.lock().unwrap();
        let entry = logs
            .get_mut(&format!("dyna.room.{room}.feed"))
            .unwrap()
            .iter_mut()
            .find(|entry| entry.seq == seq)
            .unwrap();
        entry.data["post"]["mentions"] = json!(mentions);
        entry.data["post"]["source"] = json!({
            "room": "r", "room_name": "r".repeat(20_000), "session_name": "s".repeat(20_000)
        });
        entry.data["id"] = json!("i".repeat(20_000));
    }
    let second = public_post(&kernel, &room, "second").await;

    for mode in ["around", "after", "before"] {
        let anchor = match mode {
            "after" => seq - 1,
            "before" => second,
            _ => seq,
        };
        let page = native(&kernel, &root, feed_args(mode, anchor, Some(1))).await.unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= 8 * 1024);
        let body = body(&page);
        assert_eq!(body["items"][0]["seq"], seq);
        assert_eq!(body["items"][0]["text"], "big");
        assert_eq!(body["items"][0]["id"], "i".repeat(128));
        assert_eq!(body["items"][0]["from"], "owner");
        assert_eq!(body["items"][0].as_object().unwrap().len(), 5);
    }
    let exact = native(&kernel, &root, feed_args("seq", seq, None)).await.unwrap();
    assert!(serde_json::to_vec(&exact).unwrap().len() <= 8 * 1024);
    assert_eq!(body(&exact)["text"], "big");
    assert_eq!(body(&exact)["id"], "i".repeat(128));
    assert_eq!(body(&exact)["from"], "owner");
}

#[tokio::test]
async fn room_feed_escaping_heavy_metadata_still_fits_and_pages_advance() {
    let (kernel, storage) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let noisy = "\u{1}".repeat(512);
    let seq = public_post(&kernel, &room, &noisy).await;
    {
        let mut logs = storage.logs.lock().unwrap();
        let entry = logs
            .get_mut(&format!("dyna.room.{room}.feed"))
            .unwrap()
            .iter_mut()
            .find(|entry| entry.seq == seq)
            .unwrap();
        let name = "\u{1}".repeat(128);
        entry.data["id"] = json!(name);
        entry.data["post"]["mentions"] =
            json!((0..16).map(|_| json!({"kind": "service", "name": name})).collect::<Vec<_>>());
        entry.data["post"]["source"] =
            json!({"room": "r", "room_name": name, "session_name": name});
        entry.data["from"] = json!({"kind": "service", "name": name});
    }
    let second = public_post(&kernel, &room, "second").await;

    let page = native(&kernel, &root, feed_args("after", seq - 1, Some(1))).await.unwrap();
    assert!(serde_json::to_vec(&page).unwrap().len() <= 8 * 1024);
    assert_eq!(body(&page)["items"][0]["seq"], seq);
    assert_eq!(body(&page)["items"][0]["text"], noisy);
    assert_eq!(body(&page)["items"][0]["from"], "\u{1}".repeat(128));
    assert_eq!(body(&page)["next_after_seq"], seq);
    let next = native(&kernel, &root, feed_args("after", seq, Some(1))).await.unwrap();
    assert_eq!(texts(&next), ["second"]);
    assert_eq!(body(&next)["items"][0]["seq"], second);
    for mode in ["around", "before"] {
        let anchor = if mode == "before" { second } else { seq };
        let page = native(&kernel, &root, feed_args(mode, anchor, Some(1))).await.unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= 8 * 1024);
        assert_eq!(body(&page)["items"][0]["seq"], seq);
    }

    let long = "\u{1}".repeat(3_000);
    let exact_seq = public_post(&kernel, &room, &long).await;
    let mut offset = 0;
    let mut rebuilt = String::new();
    loop {
        let mut args = feed_args("seq", exact_seq, None);
        args["offset"] = json!(offset);
        let response = native(&kernel, &root, args).await.unwrap();
        assert!(serde_json::to_vec(&response).unwrap().len() <= 8 * 1024);
        let item = body(&response);
        let chunk = item["text"].as_str().unwrap();
        assert!(!chunk.is_empty());
        rebuilt.push_str(chunk);
        let Some(next) = item["next_offset"].as_u64() else { break };
        assert!(next as usize > offset);
        offset = next as usize;
    }
    assert_eq!(rebuilt, long);
}

#[tokio::test]
async fn room_feed_around_admits_the_nearest_post_first_when_bytes_are_limited() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let noisy = "\u{1}".repeat(512);
    let earlier = public_post(&kernel, &room, &noisy).await;
    private_post(&kernel, &room, "dm").await;
    let anchor = public_post(&kernel, &room, &noisy).await;
    let later = public_post(&kernel, &room, &noisy).await;
    let page = native(&kernel, &root, feed_args("around", anchor, Some(3)))
        .await
        .unwrap();
    let page = body(&page);
    assert_eq!(page["items"][0]["seq"], anchor);
    assert_eq!(page["items"][1]["seq"], later);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["prev_before_seq"], anchor);
    let before = native(&kernel, &root, feed_args("before", anchor, Some(1)))
        .await
        .unwrap();
    assert_eq!(body(&before)["items"][0]["seq"], earlier);
}

#[tokio::test]
async fn room_feed_backward_reads_stay_bounded_without_a_head_hint() {
    let (kernel, storage) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let first = public_post(&kernel, &room, "first").await;
    for _ in 0..1_024 {
        private_post(&kernel, &room, "dm").await;
    }
    let last = public_post(&kernel, &room, "last").await;

    for (anchor, expected, max_reads) in [(first + 1, "first", 2), (u64::MAX, "last", 66)] {
        let reads = storage.log_reads.load(Ordering::Relaxed);
        let page = native(&kernel, &root, feed_args("before", anchor, Some(1)))
            .await
            .unwrap();
        assert_eq!(texts(&page), [expected]);
        let reads = storage.log_reads.load(Ordering::Relaxed) - reads;
        assert!(reads <= max_reads, "anchor {anchor}: {reads} reads, max {max_reads}");
        if anchor == u64::MAX {
            assert_eq!(body(&page)["items"][0]["seq"], last);
        }
    }
}

#[tokio::test]
async fn room_feed_backward_anchor_far_beyond_the_tail_is_clamped_to_the_raw_head() {
    let (kernel, _) = history_kernel().await;
    let (room, root) = create_room_ids(&kernel).await.unwrap();
    let only = public_post(&kernel, &room, "only").await;
    for _ in 0..3 {
        private_post(&kernel, &room, "dm").await;
    }
    for mode in ["before", "around"] {
        let args = feed_args(mode, 1_000_000_000, Some(5));
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            native(&kernel, &root, args),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(texts(&page), ["only"]);
        assert_eq!(body(&page)["items"][0]["seq"], only);
        assert_eq!(body(&page)["prev_before_seq"], Value::Null);
    }
    let overlarge = native(&kernel, &root, feed_args("seq", only, Some(21))).await;
    error_code(overlarge.unwrap_err(), "invalid_history_args");
}