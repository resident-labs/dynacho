use super::*;

use nacho_contracts::ui::UiSurface;

pub(super) async fn page(state: &RoomsState, host: &FakeHost) -> String {
    let value = owner_call(
        state,
        host,
        "render_ui",
        json!({ "slot": "dyna_rooms_session" }),
    )
    .await
    .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    serde_json::to_string(&surface).unwrap()
}

pub(super) fn event(seq: u64, session_id: &str, kind: &str, payload: Value) -> Value {
    json!({ "seq": seq, "session_id": session_id, "kind": kind, "payload": payload })
}

async fn selected_page(events: impl FnOnce(&str) -> Vec<Value>) -> String {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    *host.session_events.lock().unwrap() = events(&lead.session.id);
    page(&state, &host).await
}

#[tokio::test]
async fn two_turns_show_the_bubble_the_tool_row_and_the_markdown() {
    let rendered = selected_page(|sid| {
        vec![
            event(1, sid, "user_message", json!({ "content": "review the patch" })),
            event(
                2,
                sid,
                "context_message",
                json!({ "content": "Contacts: you=lead" }),
            ),
            event(
                3,
                sid,
                "tool_call",
                json!({ "call_id": "c1", "name": "run_command", "arguments": { "command": "cargo test" } }),
            ),
            event(
                4,
                sid,
                "tool_result",
                json!({ "call_id": "c1", "result": { "ok": true, "output": "all green" } }),
            ),
            event(5, sid, "assistant_message", json!({ "content": "patch looks fine" })),
            event(6, sid, "user_message", json!({ "content": "ship it" })),
        ]
    })
    .await;
    assert!(rendered.contains("user_bubble"));
    assert!(rendered.contains("review the patch"));
    assert!(rendered.contains("ship it"));
    assert!(rendered.contains("\"type\":\"collapsible\""));
    assert!(rendered.contains("cargo test"));
    assert!(rendered.contains("all green"));
    assert!(rendered.contains("\"type\":\"markdown\""));
    assert!(rendered.contains("patch looks fine"));
    assert!(!rendered.contains("Contacts: you=lead"));
    assert!(rendered.contains("rooms.post_dm"));
    assert!(rendered.contains("Message lead"));
}

#[tokio::test]
async fn a_failed_request_shows_the_request_failed_card() {
    let rendered = selected_page(|sid| {
        vec![
            event(1, sid, "user_message", json!({ "content": "go" })),
            event(2, sid, "error", json!({ "content": "provider timed out" })),
        ]
    })
    .await;
    assert!(rendered.contains("Request failed"));
    assert!(rendered.contains("provider timed out"));
}

#[tokio::test]
async fn an_empty_log_renders_the_composer_and_no_stream_rows() {
    let rendered = selected_page(|_| Vec::new()).await;
    assert!(rendered.contains("\"type\":\"composer\""));
    assert!(rendered.contains("rooms.post_dm"));
    assert!(!rendered.contains("user_bubble"));
    assert!(!rendered.contains("\"type\":\"markdown\""));
    assert!(!rendered.contains("\"type\":\"collapsible\""));
    assert!(rendered.contains("No messages yet"));
}

#[tokio::test]
async fn the_page_renders_without_dyna_ui_available() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let err = host
        .handle("service.dyna_ui", "get_selection", Value::Null)
        .unwrap_err();
    assert_eq!(err.code, "service_not_found");
    assert!(page(&state, &host).await.contains("Message lead"));
}
