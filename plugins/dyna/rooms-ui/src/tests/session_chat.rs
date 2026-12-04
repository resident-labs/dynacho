use super::*;

use nacho_contracts::ui::UiSurface;

pub(super) async fn page(host: &FakeHost) -> String {
    let value = owner_call(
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
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    *host.session_events.lock().unwrap() = events(&lead.session.id);
    page(&host).await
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
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let err = host
        .handle("service.dyna_ui", "get_selection", Value::Null)
        .unwrap_err();
    assert_eq!(err.code, "service_not_found");
    assert!(page(&host).await.contains("Message lead"));
}

#[test]
fn user_display_text_strips_dyna_envelopes_and_preserves_images() {
    use crate::chat::events::format_user_display_text;

    assert_eq!(
        format_user_display_text(
            "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nhello"
        ),
        "hello"
    );
    assert_eq!(
        format_user_display_text(
            "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.\n\nhi"
        ),
        "hi"
    );
    assert_eq!(
        format_user_display_text(
            "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nfirst\n\n[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.\n\nsecond"
        ),
        "first\n\nsecond"
    );
    assert_eq!(
        format_user_display_text(
            "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.\n\nsee [Image: shot.png; ref=img_1]"
        ),
        "see [shot.png]"
    );
    assert_eq!(format_user_display_text("plain message"), "plain message");
}

#[tokio::test]
async fn user_bubble_strips_dyna_envelope_from_rendered_text_and_copy() {
    let rendered = selected_page(|sid| {
        vec![event(
            1,
            sid,
            "user_message",
            json!({
                "content": "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.\n\ncheck the logs"
            }),
        )]
    })
    .await;
    assert!(rendered.contains("check the logs"));
    assert!(!rendered.contains("[Dyna] From the owner"));
}

async fn append_dm_turn_failure(host: &FakeHost, room_id: &str, session_id: &str, error: &str) {
    let entry = dyna_room::api::FeedEntry {
        id: "evt_fail_1".to_owned(),
        seq: 0,
        from: Principal::session(session_id),
        surface: Surface::Session,
        post: dyna_room::types::PostCreated {
            text: format!("turn failed: {error}"),
            home: dyna_room::types::Conversation::Dm {
                session: session_id.to_owned(),
            },
            mentions: vec![Principal::Owner],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: Vec::new(),
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    };
    let req = json!({
        "stream": format!("dyna.room.{room_id}.feed"),
        "data": serde_json::to_value(&entry).unwrap(),
    });
    let _ = host
        .kernel_call(services::STORAGE, "log_append", req)
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_dm_turn_shows_error_card_and_clears_queued_badge() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));

    let dm = json!({"room_id": room_id, "session_id": sid, "text": "hello vibe"});
    let _ = owner_call(&host, "owner_dm", dm).await.unwrap();
    let before = page(&host).await;
    assert!(before.contains("hello vibe"));
    assert!(before.contains("Queued"));

    let reason = "plugin error [no_account]: no eligible accounts for provider 'mistral-vibe'";
    append_dm_turn_failure(&host, room_id, sid, reason).await;
    let after = page(&host).await;
    assert!(after.contains("hello vibe"));
    assert!(after.contains("Not delivered"));
    assert!(!after.contains("Queued"));
    assert!(after.contains("Request failed"));
    assert!(after.contains(reason));
    assert!(!after.contains("turn failed:"));

    let retry = json!({"room_id": room_id, "session_id": sid, "text": "try again"});
    let _ = owner_call(&host, "owner_dm", retry).await.unwrap();
    let next = page(&host).await;
    assert!(next.find("hello vibe").unwrap() < next.find("Request failed").unwrap());
    assert!(next.find("Request failed").unwrap() < next.find("try again").unwrap());
    assert!(next.contains("Queued"));
}

#[tokio::test]
async fn failed_dm_turn_dedupes_error_already_in_session_transcript() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));

    let reason = "provider timed out";
    *host.session_events.lock().unwrap() = vec![
        event(1, sid, "user_message", json!({ "content": "hi" })),
        event(2, sid, "error", json!({ "content": reason })),
    ];
    let dm = json!({"room_id": room_id, "session_id": sid, "text": "hi"});
    let _ = owner_call(&host, "owner_dm", dm).await.unwrap();
    append_dm_turn_failure(&host, room_id, sid, reason).await;

    let rendered = page(&host).await;
    assert_eq!(rendered.matches("Request failed").count(), 1);
    assert!(rendered.contains("Not delivered"));
    assert!(!rendered.contains("Queued"));
}

fn numbered_messages(sid: &str, count: u64) -> Vec<Value> {
    (1..=count)
        .map(|seq| {
            let kind = if seq.is_multiple_of(2) {
                "assistant_message"
            } else {
                "user_message"
            };
            event(seq, sid, kind, json!({ "content": format!("msg-{seq:04}") }))
        })
        .collect()
}

type EventCalls = Arc<Mutex<Vec<(u64, Option<u64>)>>>;

fn recording_host() -> (FakeHost, EventCalls) {
    let calls: EventCalls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let host = FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service == services::SESSION && method == "get_events" {
                recorded.lock().unwrap().push((
                    input["after_seq"].as_u64().unwrap_or(0),
                    input["limit"].as_u64(),
                ));
            }
            None
        })),
        ..FakeHost::default()
    };
    (host, calls)
}

#[tokio::test]
async fn session_page_pages_past_1000_events_and_renders_latest_1000() {
    let (host, calls) = recording_host();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = numbered_messages(sid, 2500);

    let rendered = page(&host).await;
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(0, None), (1000, Some(1000)), (2000, Some(1000))]
    );
    assert!(!rendered.contains("msg-0001"));
    assert!(!rendered.contains("msg-1500"));
    assert!(rendered.contains("msg-1501"));
    assert!(rendered.contains("msg-2500"));
    assert!(!rendered.contains("Streaming..."));
    assert!(!rendered.contains("Thinking..."));
    let first = rendered.find("msg-1501").unwrap();
    let middle = rendered.find("msg-2000").unwrap();
    let last = rendered.find("msg-2500").unwrap();
    assert!(first < middle && middle < last);
}

#[tokio::test]
async fn session_page_stops_cleanly_at_exact_page_boundary() {
    let (host, calls) = recording_host();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = numbered_messages(sid, 2000);

    let rendered = page(&host).await;
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(0, None), (1000, Some(1000)), (2000, Some(1000))]
    );
    assert!(!rendered.contains("msg-0001"));
    assert!(!rendered.contains("msg-1000"));
    assert!(rendered.contains("msg-1001"));
    assert!(rendered.contains("msg-2000"));
    assert!(rendered.find("msg-1001").unwrap() < rendered.find("msg-2000").unwrap());
}

#[tokio::test]
async fn nonadvancing_cursor_stops_paging_without_rendering_partial_pages() {
    let calls = Arc::new(Mutex::new(0usize));
    let calls_hook = Arc::clone(&calls);
    let host = FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service != services::SESSION || method != "get_events" {
                return None;
            }
            *calls_hook.lock().unwrap() += 1;
            let sid = input["session_id"].as_str().unwrap_or_default();
            Some(Ok(json!({ "events": numbered_messages(sid, 1000) })))
        })),
        ..FakeHost::default()
    };
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));

    let rendered = page(&host).await;
    assert_eq!(*calls.lock().unwrap(), 2);
    assert!(!rendered.contains("msg-0001"));
    assert!(rendered.contains("No messages yet"));
}

#[tokio::test]
async fn later_page_failure_returns_empty_without_rendering_old_page() {
    let host = FakeHost {
        services: Some(Box::new(|service, method, input| {
            if service == services::SESSION
                && method == "get_events"
                && input["after_seq"].as_u64().unwrap_or(0) > 0
            {
                return Some(Err(HostError::new("unavailable", "page 2 failed")));
            }
            None
        })),
        ..FakeHost::default()
    };
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    *host.session_events.lock().unwrap() = numbered_messages(&lead.session.id, 1500);

    let rendered = page(&host).await;
    assert!(!rendered.contains("msg-0001"));
    assert!(!rendered.contains("msg-1000"));
    assert!(rendered.contains("No messages yet"));
}
