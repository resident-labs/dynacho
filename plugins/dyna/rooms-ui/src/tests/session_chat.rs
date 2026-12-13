use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nacho_contracts::ui::UiSurface;
use tokio::sync::Notify;

use super::*;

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
    assert!(rendered.contains("\"id\":\"context-message-"));
    assert!(rendered.contains("\"title\":\"Context update · Contacts: you=lead\""));
    assert!(rendered.contains("Contacts: you=lead"));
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
fn user_display_text_converts_image_mentions_without_stripping_raw_text() {
    use crate::chat::events::format_user_display_text;

    assert_eq!(
        format_user_display_text("see [Image: shot.png; ref=img_1]"),
        "see [shot.png]"
    );
    let draft = "[Dyna] From the Dyna engine, as a system notice. No reply is delivered.\n\npasted";
    assert_eq!(format_user_display_text(draft), draft);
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
        host_exported_paths: false,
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

fn numbered_range(sid: &str, start: u64, end: u64) -> Vec<Value> {
    (start..=end)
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

fn numbered_messages(sid: &str, count: u64) -> Vec<Value> {
    numbered_range(sid, 1, count)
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

fn take_calls(calls: &EventCalls) -> Vec<(u64, Option<u64>)> {
    std::mem::take(&mut *calls.lock().unwrap())
}

async fn select_lead(host: &FakeHost) -> (String, String) {
    let created = setup_room(host).await;
    let room_id = created.room.id;
    let lead = start_child(host, &room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    (room_id, lead.session.id)
}

fn set_live_draft(host: &FakeHost, sid: &str, stream: &str, exec: Option<&str>) {
    *host.loop_running.lock().unwrap() = true;
    let mut kv = host.kv.lock().unwrap();
    kv.insert(("loop_stream".to_owned(), sid.to_owned()), json!(stream));
    if let Some(text) = exec {
        kv.insert(
            ("exec_stream".to_owned(), sid.to_owned()),
            json!({ "text": text, "backend": "container" }),
        );
    }
}

#[tokio::test]
async fn session_page_pages_past_1000_events_and_renders_latest_1000() {
    let (host, calls) = recording_host();
    let (_, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 2500);

    let rendered = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![
            (0, Some(1000)),
            (1000, Some(1000)),
            (2000, Some(1000)),
            (2500, Some(1000)),
        ]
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
    let (_, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 2000);

    let rendered = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![(0, Some(1000)), (1000, Some(1000)), (2000, Some(1000))]
    );
    assert!(!rendered.contains("msg-0001"));
    assert!(!rendered.contains("msg-1000"));
    assert!(rendered.contains("msg-1001"));
    assert!(rendered.contains("msg-2000"));
    assert!(rendered.find("msg-1001").unwrap() < rendered.find("msg-2000").unwrap());
}

#[tokio::test]
async fn second_draft_only_render_of_long_session_starts_from_cursor_with_bounded_requests() {
    let (host, calls) = recording_host();
    let (_, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 2500);
    set_live_draft(&host, &sid, "draft one", Some("cargo check"));

    let first = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![
            (0, Some(1000)),
            (1000, Some(1000)),
            (2000, Some(1000)),
            (2500, Some(1000)),
        ]
    );
    assert!(first.contains("msg-1501"));
    assert!(first.contains("msg-2500"));
    assert!(first.contains("draft one"));
    assert!(first.contains("cargo check"));

    set_live_draft(&host, &sid, "draft two", Some("cargo check"));
    let second = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(2500, Some(1000))]);
    assert!(!second.contains("msg-1500"));
    assert!(second.contains("msg-1501"));
    assert!(second.contains("msg-2500"));
    assert!(second.contains("draft two"));
    assert!(!second.contains("draft one"));
    assert!(second.contains("cargo check"));
}

#[tokio::test]
async fn ordered_append_across_page_boundary() {
    let (host, calls) = recording_host();
    let (_, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 1000);

    let first = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(0, Some(1000)), (1000, Some(1000))]);
    assert!(first.contains("msg-0001"));
    assert!(first.contains("msg-1000"));

    host.session_events
        .lock()
        .unwrap()
        .extend(numbered_range(&sid, 1001, 2200));
    let second = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![(1000, Some(1000)), (2000, Some(1000)), (2200, Some(1000))]
    );
    assert!(!second.contains("msg-1200"));
    assert!(second.find("msg-1201").unwrap() < second.find("msg-2000").unwrap());
    assert!(second.find("msg-2000").unwrap() < second.find("msg-2001").unwrap());
    assert!(second.find("msg-2001").unwrap() < second.find("msg-2200").unwrap());

    host.session_events
        .lock()
        .unwrap()
        .extend(numbered_range(&sid, 2201, 2250));
    let third = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![(2200, Some(1000)), (2250, Some(1000))]
    );
    assert!(!third.contains("msg-1250"));
    assert!(third.find("msg-1251").unwrap() < third.find("msg-2200").unwrap());
    assert!(third.find("msg-2200").unwrap() < third.find("msg-2201").unwrap());
    assert!(third.find("msg-2201").unwrap() < third.find("msg-2250").unwrap());
}

#[tokio::test]
async fn short_nonempty_pages_continue_until_empty() {
    let calls: EventCalls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let host = FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service != services::SESSION || method != "get_events" {
                return None;
            }
            let after = input["after_seq"].as_u64().unwrap_or(0);
            let limit = input["limit"].as_u64();
            recorded.lock().unwrap().push((after, limit));
            let sid = input["session_id"].as_str().unwrap_or_default();
            let end = (after + 300).min(750);
            let events = if after >= 750 {
                Vec::new()
            } else {
                numbered_range(sid, after + 1, end)
            };
            Some(Ok(json!({ "events": events })))
        })),
        ..FakeHost::default()
    };
    select_lead(&host).await;

    let first = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![
            (0, Some(1000)),
            (300, Some(1000)),
            (600, Some(1000)),
            (750, Some(1000)),
        ]
    );
    assert!(first.find("msg-0001").unwrap() < first.find("msg-0301").unwrap());
    assert!(first.find("msg-0301").unwrap() < first.find("msg-0601").unwrap());
    assert!(first.find("msg-0601").unwrap() < first.find("msg-0750").unwrap());

    let second = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(750, Some(1000))]);
    assert!(second.contains("msg-0001"));
    assert!(second.contains("msg-0750"));
}

#[tokio::test]
async fn long_session_pages_to_tail_on_first_render_then_reads_from_cursor() {
    let (host, calls) = recording_host();
    let (_, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 9500);

    let first = page(&host).await;
    let mut expected_calls: Vec<(u64, Option<u64>)> =
        (0..10).map(|i| (i * 1000, Some(1000))).collect();
    expected_calls.push((9500, Some(1000)));
    assert_eq!(take_calls(&calls), expected_calls);
    assert!(!first.contains("msg-8500"));
    assert!(first.find("msg-8501").unwrap() < first.find("msg-9001").unwrap());
    assert!(first.find("msg-9001").unwrap() < first.find("msg-9500").unwrap());
    assert!(!first.contains("Couldn't load messages"));
    assert!(!first.contains("Couldn't refresh messages"));
    assert!(!first.contains("No messages yet"));

    let second = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(9500, Some(1000))]);
    assert!(!second.contains("msg-8500"));
    assert!(second.contains("msg-8501"));
    assert!(second.contains("msg-9500"));
    assert!(!second.contains("Couldn't refresh messages"));
}

#[tokio::test]
async fn later_page_failure_retains_tail_preserves_draft_and_resumes() {
    let calls: EventCalls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let fail_later = Arc::new(AtomicBool::new(true));
    let failing = Arc::clone(&fail_later);
    let host = FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service != services::SESSION || method != "get_events" {
                return None;
            }
            let after = input["after_seq"].as_u64().unwrap_or(0);
            recorded
                .lock()
                .unwrap()
                .push((after, input["limit"].as_u64()));
            if after > 0 && failing.load(Ordering::SeqCst) {
                return Some(Err(HostError::new("unavailable", "page 2 failed")));
            }
            None
        })),
        ..FakeHost::default()
    };
    let (_, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 1500);
    set_live_draft(&host, &sid, "still typing", None);

    let first = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(0, Some(1000)), (1000, Some(1000))]);
    assert!(first.find("msg-0001").unwrap() < first.find("msg-1000").unwrap());
    assert!(first.find("msg-1000").unwrap() < first.find("still typing").unwrap());
    assert!(first.find("still typing").unwrap() < first.find("Couldn't refresh messages").unwrap());
    assert!(!first.contains("Couldn't load messages"));
    assert!(!first.contains("No messages yet"));

    fail_later.store(false, Ordering::SeqCst);
    let second = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![(1000, Some(1000)), (1500, Some(1000))]
    );
    assert!(!second.contains("msg-0500"));
    assert!(second.find("msg-0501").unwrap() < second.find("msg-1500").unwrap());
    assert!(second.contains("still typing"));
    assert!(!second.contains("Couldn't refresh messages"));
    assert!(!second.contains("Couldn't load messages"));
}

#[tokio::test]
async fn nonadvancing_cursor_on_later_page_retains_tail_and_stops() {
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
    select_lead(&host).await;

    let rendered = page(&host).await;
    assert_eq!(*calls.lock().unwrap(), 2);
    assert!(rendered.find("msg-0001").unwrap() < rendered.find("msg-1000").unwrap());
    assert!(rendered.find("msg-1000").unwrap() < rendered.find("Couldn't refresh messages").unwrap());
    assert!(!rendered.contains("Couldn't load messages"));
    assert!(!rendered.contains("No messages yet"));
}

async fn render_first_page_failure(
    response: impl Fn(&str) -> Result<Value, HostError> + Send + Sync + 'static,
    with_draft: bool,
) -> String {
    let host = FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service == services::SESSION && method == "get_events" {
                let sid = input["session_id"].as_str().unwrap_or_default();
                return Some(response(sid));
            }
            None
        })),
        ..FakeHost::default()
    };
    let (_, sid) = select_lead(&host).await;
    if with_draft {
        set_live_draft(&host, &sid, "live while broken", None);
    }
    page(&host).await
}

#[tokio::test]
async fn first_page_failures_render_read_error_never_no_messages_yet() {
    let err = render_first_page_failure(
        |_| Err(HostError::new("unavailable", "log offline")),
        true,
    )
    .await;
    assert!(err.contains("Couldn't load messages"));
    assert!(err.contains("log offline"));
    assert!(err.contains("live while broken"));
    assert!(!err.contains("Couldn't refresh messages"));
    assert!(!err.contains("No messages yet"));

    let bad_json = render_first_page_failure(|_| Ok(json!({ "broken": true })), false).await;
    assert!(bad_json.contains("Couldn't load messages"));
    assert!(!bad_json.contains("Couldn't refresh messages"));
    assert!(!bad_json.contains("No messages yet"));

    let bad_cursor = render_first_page_failure(
        |sid| {
            Ok(json!({
                "events": [event(0, sid, "user_message", json!({ "content": "zero" }))]
            }))
        },
        false,
    )
    .await;
    assert!(bad_cursor.contains("Couldn't load messages"));
    assert!(!bad_cursor.contains("Couldn't refresh messages"));
    assert!(!bad_cursor.contains("No messages yet"));
}

#[tokio::test]
async fn cached_refresh_failure_retains_tail_and_cached_empty_failure_renders_error() {
    let fail = Arc::new(AtomicBool::new(false));
    let failing = Arc::clone(&fail);
    let host = FakeHost {
        services: Some(Box::new(move |service, method, _| {
            let broken = service == services::SESSION
                && method == "get_events"
                && failing.load(Ordering::SeqCst);
            broken.then(|| Ok(json!({ "broken": true })))
        })),
        ..FakeHost::default()
    };
    let (room_id, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 1200);
    let warm = page(&host).await;
    assert!(warm.contains("msg-0201"));
    assert!(warm.contains("msg-1200"));
    assert!(!warm.contains("Couldn't refresh messages"));

    let empty = start_child(&host, &room_id, "empty", &sid).await;
    host.set_selection(Some(room_id.as_str()), Some(empty.session.id.as_str()));
    assert!(page(&host).await.contains("No messages yet"));

    fail.store(true, Ordering::SeqCst);
    let empty_err = page(&host).await;
    assert!(empty_err.contains("Couldn't load messages"));
    assert!(!empty_err.contains("Couldn't refresh messages"));
    assert!(!empty_err.contains("No messages yet"));

    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    set_live_draft(&host, &sid, "draft during outage", None);
    let kept = page(&host).await;
    assert!(kept.find("msg-0201").unwrap() < kept.find("msg-1200").unwrap());
    assert!(kept.find("msg-1200").unwrap() < kept.find("draft during outage").unwrap());
    assert!(
        kept.find("draft during outage").unwrap() < kept.find("Couldn't refresh messages").unwrap()
    );
    assert!(!kept.contains("Couldn't load messages"));
    assert!(!kept.contains("No messages yet"));

    fail.store(false, Ordering::SeqCst);
    let recovered = page(&host).await;
    assert!(recovered.contains("msg-0201"));
    assert!(recovered.contains("msg-1200"));
    assert!(recovered.contains("draft during outage"));
    assert!(!recovered.contains("Couldn't refresh messages"));

    host.session_events
        .lock()
        .unwrap()
        .extend(numbered_range(&sid, 1201, 1202));
    let resumed = page(&host).await;
    assert!(!resumed.contains("msg-0202"));
    assert!(resumed.contains("msg-0203"));
    assert!(resumed.contains("msg-1202"));
    assert!(!resumed.contains("Couldn't refresh messages"));
}

#[tokio::test]
async fn hidden_retained_tail_does_not_show_no_messages_yet() {
    let (host, calls) = recording_host();
    let (_, sid) = select_lead(&host).await;
    let mut events = numbered_range(&sid, 1, 5);
    events.extend((6..=1005).map(|seq| {
        event(
            seq,
            &sid,
            "unknown_hidden_event",
            json!({ "content": format!("ctx-{seq}") }),
        )
    }));
    *host.session_events.lock().unwrap() = events;

    let first = page(&host).await;
    assert_eq!(
        take_calls(&calls),
        vec![(0, Some(1000)), (1000, Some(1000)), (1005, Some(1000))]
    );
    assert!(!first.contains("No messages yet"));
    assert!(!first.contains("Couldn't load messages"));
    assert!(!first.contains("Couldn't refresh messages"));
    assert!(!first.contains("msg-0001"));
    assert!(!first.contains("ctx-1005"));
    assert!(first.contains("\"type\":\"composer\""));

    let second = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(1005, Some(1000))]);
    assert!(!second.contains("No messages yet"));
    assert!(!second.contains("Couldn't load messages"));
    assert!(!second.contains("Couldn't refresh messages"));
}

fn post_events_for_rename(sid: &str, root_id: &str, ci_id: &str) -> Vec<Value> {
    let sent_output =
        json!({ "event_id": "e1", "seq": 1, "delivered_to": [root_id, ci_id] }).to_string();
    vec![
        event(1, sid, "user_message", json!({ "content": "report" })),
        event(
            2,
            sid,
            "tool_call",
            json!({
                "call_id": "p2",
                "name": "post",
                "arguments": { "text": "Status", "mentions": ["@parent", "ci-lead"] }
            }),
        ),
        event(
            3,
            sid,
            "tool_result",
            json!({
                "call_id": "p2",
                "result": { "ok": true, "summary": "post sent", "output": sent_output }
            }),
        ),
        event(
            4,
            sid,
            "tool_call",
            json!({
                "call_id": "p4",
                "name": "post",
                "arguments": { "text": "Heads up", "mentions": ["@siblings"] }
            }),
        ),
    ]
}

#[tokio::test]
async fn cached_post_labels_update_on_room_and_session_rename_without_new_events() {
    let (host, calls) = recording_host();
    let created = setup_room(&host).await;
    let room_id = created.room.id;
    let root_id = created.root_session.id;
    let lead = start_child(&host, &room_id, "lead", &root_id).await;
    let ci = start_child(&host, &room_id, "ci-lead", &root_id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = post_events_for_rename(&sid, &root_id, &ci.session.id);

    let first = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(0, Some(1000)), (4, Some(1000))]);
    assert!(first.contains("\"→ root, ci-lead in #dyna\""));
    assert!(first.contains("\"→ ci-lead in #dyna\""));

    let rename = json!({ "room_id": &room_id, "name": "ops" });
    owner_call(&host, "update_room", rename).await.unwrap();
    let tree_key = format!("room:{room_id}");
    let mut tree = host.rooms_kv_get("dyna_rooms_tree", &tree_key).await.unwrap();
    tree["sessions"][&ci.session.id]["name"] = json!("release-ci");
    host.rooms_kv_put("dyna_rooms_tree", &tree_key, tree).await;

    let second = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(4, Some(1000))]);
    assert!(second.contains("\"→ root, release-ci in #ops\""));
    assert!(second.contains("\"→ release-ci in #ops\""));
    assert!(!second.contains("ci-lead"));
    assert!(!second.contains("#dyna"));
}

#[tokio::test]
async fn cross_session_isolation_and_bounded_cache_eviction() {
    let (host, calls) = recording_host();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let mut sids = Vec::new();
    for idx in 1..=5 {
        let child = start_child(&host, room_id, &format!("s{idx}"), &created.root_session.id).await;
        let sid = child.session.id;
        host.session_events.lock().unwrap().push(event(
            1,
            &sid,
            "user_message",
            json!({ "content": format!("only-in-s{idx}") }),
        ));
        sids.push(sid);
    }

    for (idx, sid) in sids.iter().enumerate() {
        host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
        let rendered = page(&host).await;
        assert_eq!(take_calls(&calls), vec![(0, Some(1000)), (1, Some(1000))]);
        assert!(rendered.contains(&format!("only-in-s{}", idx + 1)));
        if idx > 0 {
            assert!(!rendered.contains(&format!("only-in-s{idx}")));
        }
    }

    host.set_selection(Some(room_id.as_str()), Some(sids[4].as_str()));
    assert!(page(&host).await.contains("only-in-s5"));
    assert_eq!(take_calls(&calls), vec![(1, Some(1000))]);

    host.set_selection(Some(room_id.as_str()), Some(sids[0].as_str()));
    assert!(page(&host).await.contains("only-in-s1"));
    assert_eq!(take_calls(&calls), vec![(0, Some(1000)), (1, Some(1000))]);
}

struct OverlapHost<'a> {
    inner: &'a FakeHost,
    sid: String,
    calls_at_1000: AtomicUsize,
    first_started: Arc<Notify>,
    release_first: Arc<Notify>,
}

impl OverlapHost<'_> {
    async fn intercept_events(&self, after: u64) -> Result<Value, HostError> {
        if after == 1000 {
            if self.calls_at_1000.fetch_add(1, Ordering::SeqCst) == 0 {
                self.first_started.notify_one();
                self.release_first.notified().await;
                return Ok(json!({ "events": numbered_range(&self.sid, 1001, 1005) }));
            }
            return Ok(json!({ "events": numbered_range(&self.sid, 1001, 1010) }));
        }
        Ok(json!({ "events": [] }))
    }
}

impl Host for OverlapHost<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == services::SESSION && method == "get_events" {
            let after = input["after_seq"].as_u64().unwrap_or(0);
            return Box::pin(self.intercept_events(after));
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }
}

async fn page_with<H: Host + ?Sized>(state: &UiState, host: &H) -> String {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let value = api::dispatch(state, host, meta, json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    serde_json::to_string(&surface).unwrap()
}

#[tokio::test]
async fn overlapping_renders_do_not_overwrite_newer_cached_snapshot() {
    let (host, calls) = recording_host();
    let (_, sid) = select_lead(&host).await;
    *host.session_events.lock().unwrap() = numbered_messages(&sid, 1000);
    assert!(page(&host).await.contains("msg-1000"));
    take_calls(&calls);

    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let overlap = OverlapHost {
        inner: &host,
        sid: sid.clone(),
        calls_at_1000: AtomicUsize::new(0),
        first_started: Arc::clone(&first_started),
        release_first: Arc::clone(&release_first),
    };
    let r1 = page_with(&host.ui_state, &overlap);
    let r2 = async {
        first_started.notified().await;
        let out = page_with(&host.ui_state, &overlap).await;
        release_first.notify_one();
        out
    };
    let (rendered1, rendered2) = tokio::join!(r1, r2);
    assert!(rendered2.contains("msg-1010"));
    assert!(rendered1.contains("msg-1010"));

    host.session_events
        .lock()
        .unwrap()
        .extend(numbered_range(&sid, 1001, 1010));
    let rendered3 = page(&host).await;
    assert_eq!(take_calls(&calls), vec![(1010, Some(1000))]);
    assert!(rendered3.contains("msg-1010"));
}

#[tokio::test]
async fn blank_final_notice_is_visible_only_in_the_selected_private_chat() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room = &created.room.id;
    let root = &created.root_session.id;
    let worker = start_child(&host, room, "worker", root).await;
    let sid = &worker.session.id;
    let entry = json!({
        "id":"turn_0", "seq":0, "from":{"kind":"engine"}, "surface":"engine",
        "post":{"text":"No answer was returned.","home":{"kind":"dm","session":sid},"mentions":[{"kind":"owner"}]},
        "notice_kind":{"kind":"blank_final_reply"}, "created_at_ms":100
    });
    let appended = host.kernel_call(services::STORAGE, "log_append",
        json!({"stream":format!("dyna.room.{room}.feed"),"data":entry})).await.unwrap();
    owner_call(&host, "owner_post", json!({"room_id":room,"text":"public marker"})).await.unwrap();
    let key = format!("sess:{sid}");
    let mut rt = host.rooms_kv_get(ROOMS_SESS_NS, &key).await.unwrap();
    rt["owner_dm_notice_seq"] = appended["seq"].clone();
    host.rooms_kv_put(ROOMS_SESS_NS, &key, rt).await;
    host.set_selection(Some(room), Some(sid));
    let selected = page(&host).await;
    assert_eq!(selected.matches("Engine · No answer was returned.").count(), 1);
    assert!(!selected.contains("Request failed"));
    host.set_selection(Some(room), Some(root));
    assert!(!page(&host).await.contains("No answer was returned."));
    host.set_selection(Some(room), None);
    let rows = super::feed_tail::feed_rows(&host).await;
    let feed = serde_json::to_string(&rows).unwrap();
    assert!(feed.contains("public marker"));
    assert!(!feed.contains("No answer was returned."));
}
