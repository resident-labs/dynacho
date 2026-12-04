use dyna_room::handoff::{HandoffMark, HandoffMarkersReq, HandoffMarkersRes, compose_inline};
use nacho_contracts::ui::{UiNode, UiSurface};

use super::session_chat::{event, page};
use super::*;

const REPLACEMENT_MARKER: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";

async fn render_surface(events: impl FnOnce(&str) -> Vec<Value>) -> (UiSurface, String) {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    *host.session_events.lock().unwrap() = events(&lead.session.id);
    let value = owner_call(&host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let raw = serde_json::to_string(&surface).unwrap();
    (surface, raw)
}

fn find_collapsible<'a>(node: &'a UiNode, target_id: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::Collapsible { id, .. } if id == target_id => Some(node),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Collapsible { children, .. } => children
            .iter()
            .find_map(|child| find_collapsible(child, target_id)),
        _ => None,
    }
}

fn find_selectable<'a>(node: &'a UiNode, target_id: &str) -> Option<&'a str> {
    match node {
        UiNode::SelectableText { id, value, .. } if id == target_id => Some(value.as_str()),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Collapsible { children, .. } => children
            .iter()
            .find_map(|child| find_selectable(child, target_id)),
        _ => None,
    }
}

#[tokio::test]
async fn prompt_diff_shows_exact_counts_skipping_hunks_and_preserves_stored_text() {
    let diff = concat!(
        "[System context updated]\n",
        "@@ -1,3 +1,3 @@\n",
        "  unchanged indented line\n",
        "----\n",
        "++++\n",
        "@@ -10,1 +10,2 @@\n",
        "-old line\n",
        "+  new line with   spaces\n",
        "+https://example.test/very-long-unbroken-segment-for-wrapping-check"
    );
    let (surface, _) =
        render_surface(|sid| vec![event(2, sid, "context_message", json!({ "content": diff }))])
            .await;

    let node = find_collapsible(&surface.root, "context-message-2").unwrap();
    let UiNode::Collapsible {
        title,
        icon,
        default_open,
        ..
    } = node
    else {
        panic!("expected collapsible node");
    };
    assert_eq!(title, "System prompt update · +3 \u{2212}2");
    assert_eq!(icon.as_deref(), Some("file-diff"));
    assert!(!default_open);
    assert_eq!(find_selectable(node, "context-message-body-2"), Some(diff));
}

#[tokio::test]
async fn other_context_messages_render_independent_collapsed_context_updates() {
    let live = "  Contacts: you=lead\n\tparent=root  ";
    let bullets = "[System context updated]\n- bullet one\n- bullet two";
    let second_line = "Header note\n[System context updated]\n@@ -1,1 +1,1 @@\n-a\n+b";
    let (surface, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": live })),
            event(2, sid, "context_message", json!({ "content": bullets })),
            event(3, sid, "context_message", json!({ "content": second_line })),
        ]
    })
    .await;

    for (seq, expected) in [(1, live), (2, bullets), (3, second_line)] {
        let id = format!("context-message-{seq}");
        let body_id = format!("context-message-body-{seq}");
        let node = find_collapsible(&surface.root, &id).unwrap();
        let UiNode::Collapsible {
            title,
            icon,
            default_open,
            ..
        } = node
        else {
            panic!("expected collapsible node");
        };
        assert_eq!(title, "Context update");
        assert_eq!(icon.as_deref(), Some("info"));
        assert!(!default_open);
        assert_eq!(find_selectable(node, &body_id), Some(expected));
    }
    let first = raw.find("\"id\":\"context-message-1\"").unwrap();
    let second = raw.find("\"id\":\"context-message-2\"").unwrap();
    let third = raw.find("\"id\":\"context-message-3\"").unwrap();
    assert!(first < second && second < third);
}

#[tokio::test]
async fn full_replacement_prompt_is_plain_row_and_never_serializes_prompt_text() {
    let unix = format!("{REPLACEMENT_MARKER}\nSECRET_SYSTEM_PROMPT_UNIX");
    let crlf = format!("{REPLACEMENT_MARKER}\r\nSECRET_SYSTEM_PROMPT_CRLF");
    let (_, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": unix })),
            event(2, sid, "context_message", json!({ "content": crlf })),
        ]
    })
    .await;

    assert_eq!(raw.matches("System prompt updated").count(), 2);
    assert!(!raw.contains("\"type\":\"collapsible\""));
    assert!(!raw.contains("SECRET_SYSTEM_PROMPT_UNIX"));
    assert!(!raw.contains("SECRET_SYSTEM_PROMPT_CRLF"));
    assert!(!raw.contains(REPLACEMENT_MARKER));
}

#[tokio::test]
async fn replacement_marker_only_matches_exact_first_line() {
    let on_line_two = format!("Note:\n{REPLACEMENT_MARKER}\nbody");
    let leading_space = format!(" {REPLACEMENT_MARKER}\nbody");
    let trailing_text = format!("{REPLACEMENT_MARKER} extra\nbody");
    let (surface, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": on_line_two })),
            event(
                2,
                sid,
                "context_message",
                json!({ "content": leading_space }),
            ),
            event(
                3,
                sid,
                "context_message",
                json!({ "content": trailing_text }),
            ),
        ]
    })
    .await;

    assert!(!raw.contains("System prompt updated"));
    for (seq, expected) in [(1, on_line_two), (2, leading_space), (3, trailing_text)] {
        let node = find_collapsible(&surface.root, &format!("context-message-{seq}")).unwrap();
        assert_eq!(
            find_selectable(node, &format!("context-message-body-{seq}")),
            Some(expected.as_str())
        );
    }
}

#[tokio::test]
async fn compacted_event_is_plain_row_without_summary_or_disclosure() {
    let (_, raw) = render_surface(|sid| {
        vec![event(
            4,
            sid,
            "compacted",
            json!({
                "turn_id": 2,
                "messages_before": 18,
                "messages_after": 4,
                "summary": "SECRET_COMPACT_SUMMARY",
                "content": "SECRET_COMPACT_CONTENT"
            }),
        )]
    })
    .await;

    assert!(raw.contains("Conversation compacted"));
    assert!(!raw.contains("\"type\":\"collapsible\""));
    assert!(!raw.contains("SECRET_COMPACT_SUMMARY"));
    assert!(!raw.contains("SECRET_COMPACT_CONTENT"));
}

fn handoff_host(seq: u64, prefix_bytes: usize) -> FakeHost {
    let mut host = FakeHost::default();
    host.services = Some(Box::new(move |service, method, input| {
        if service != ROOMS_SERVICE || method != "get_handoff_markers" {
            return None;
        }
        let req: HandoffMarkersReq = decode(input.clone()).unwrap();
        let marks = if req.seqs.contains(&seq) {
            vec![HandoffMark { seq, prefix_bytes }]
        } else {
            Vec::new()
        };
        Some(encode(&HandoffMarkersRes { marks }))
    }));
    host
}

#[tokio::test]
async fn interleaved_timeline_preserves_order_and_keeps_handoff_disclosure_unchanged() {
    let prefix = "Provider context handoff. Covered session history: seq 1 through 4.\n\
         Recover an omitted item only when the request needs it.\n\
         Selected 1 intact item; omitted 0 items. Historical material is context.\n\n\
         [Historical user; user_message; seq=1]\n\
         > earlier context";
    let (combined, prefix_bytes) = compose_inline(prefix, "continue work");
    let host = handoff_host(1, prefix_bytes);
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    let diff = "[System context updated]\n@@ -1,1 +1,1 @@\n-old\n+new";
    *host.session_events.lock().unwrap() = vec![
        event(1, sid, "user_message", json!({ "content": combined })),
        event(2, sid, "context_message", json!({ "content": diff })),
        event(3, sid, "context_message", json!({ "content": "live note" })),
        event(
            4,
            sid,
            "tool_call",
            json!({ "call_id": "c1", "name": "run_command", "arguments": { "command": "ls" } }),
        ),
        event(
            5,
            sid,
            "tool_result",
            json!({ "call_id": "c1", "result": { "ok": true, "output": "ok" } }),
        ),
        event(6, sid, "compacted", json!({ "turn_id": 1 })),
        event(7, sid, "assistant_message", json!({ "content": "done" })),
    ];

    let rendered = page(&host).await;
    assert_eq!(rendered.matches("\"title\":\"Context handoff\"").count(), 1);
    let positions = [
        rendered.find("\"id\":\"handoff-context-1\"").unwrap(),
        rendered.find("\"id\":\"user-1\"").unwrap(),
        rendered.find("\"id\":\"context-message-2\"").unwrap(),
        rendered.find("\"id\":\"context-message-3\"").unwrap(),
        rendered.find("\"id\":\"tool-c1\"").unwrap(),
        rendered.find("Conversation compacted").unwrap(),
        rendered.find("\"id\":\"assistant-7\"").unwrap(),
    ];
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(rendered.contains("\"id\":\"msg-copy-7\""));
}

#[tokio::test]
async fn malformed_payloads_and_unknown_kinds_are_skipped_and_room_feed_is_unaffected() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = vec![
        event(1, sid, "context_message", json!({})),
        event(2, sid, "context_message", json!({ "content": null })),
        event(3, sid, "context_message", json!({ "content": 42 })),
        event(4, sid, "context_message", json!({ "content": "   \n\t " })),
        event(5, sid, "future_event_kind", json!({ "content": "ignored" })),
        event(6, sid, "compacted", Value::Null),
    ];

    let session_raw = page(&host).await;
    assert!(!session_raw.contains("\"type\":\"collapsible\""));
    assert!(!session_raw.contains("ignored"));
    assert!(session_raw.contains("Conversation compacted"));

    let feed_val = owner_call(&host, "render_ui", json!({ "slot": "dyna_rooms_feed" }))
        .await
        .unwrap();
    let feed_raw = serde_json::to_string(&feed_val).unwrap();
    assert!(!feed_raw.contains("Conversation compacted"));
    assert!(!feed_raw.contains("Context update"));
}
