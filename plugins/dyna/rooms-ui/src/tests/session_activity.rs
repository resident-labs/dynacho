use dyna_room::handoff::{HandoffMark, HandoffMarkersReq, HandoffMarkersRes, compose_inline};
use nacho_contracts::ui::{DiffLine, DiffLineKind, UiNode, UiSurface};

use super::session_chat::{event, page};
use super::*;

const REPLACEMENT_MARKER: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";

async fn render_surface(events: impl FnOnce(&str) -> Vec<Value>) -> (String, UiSurface, String) {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = events(&sid);
    let value = owner_call(&host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let raw = serde_json::to_string(&surface).unwrap();
    (sid, surface, raw)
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

fn expected_diff_lines() -> Vec<DiffLine> {
    [
        (DiffLineKind::Context, "@@ -1,3 +1,3 @@"),
        (DiffLineKind::Context, " unchanged indented line"),
        (DiffLineKind::Remove, "---"),
        (DiffLineKind::Add, "+++"),
        (DiffLineKind::Context, "@@ -10,1 +10,2 @@"),
        (DiffLineKind::Remove, "old line"),
        (DiffLineKind::Add, "  new line with   spaces"),
        (
            DiffLineKind::Add,
            "https://example.test/very-long-unbroken-segment-for-horizontal-scroll-check",
        ),
    ]
    .into_iter()
    .map(|(kind, text)| DiffLine {
        kind,
        line_no: None,
        text: text.to_owned(),
    })
    .collect()
}

#[tokio::test]
async fn prompt_diff_uses_diff_view_with_hunks_exact_counts_and_unmodified_prose() {
    let diff = concat!(
        "[System context updated]\n",
        "@@ -1,3 +1,3 @@\n",
        "  unchanged indented line\n",
        "----\n",
        "++++\n",
        "@@ -10,1 +10,2 @@\n",
        "-old line\n",
        "+  new line with   spaces\n",
        "+https://example.test/very-long-unbroken-segment-for-horizontal-scroll-check"
    );
    let (sid, surface, _) =
        render_surface(|sid| vec![event(2, sid, "context_message", json!({ "content": diff }))])
            .await;

    let id = format!("context-message-{sid}-2");
    let node = find_collapsible(&surface.root, &id).unwrap();
    let UiNode::Collapsible {
        title,
        subtitle,
        icon,
        default_open,
        children,
        ..
    } = node
    else {
        panic!("expected collapsible node");
    };
    assert_eq!(title, "System prompt update · +3 \u{2212}2");
    assert_eq!(subtitle, &None);
    assert_eq!(icon.as_deref(), Some("file-diff"));
    assert!(!default_open);
    assert_eq!(children.len(), 1);
    let UiNode::DiffView {
        path,
        additions,
        deletions,
        lines,
    } = &children[0]
    else {
        panic!("expected DiffView child");
    };
    assert_eq!(path, "System prompt");
    assert_eq!((*additions, *deletions), (3, 2));
    assert_eq!(lines, &expected_diff_lines());
}

#[tokio::test]
async fn other_context_messages_join_preview_lines_and_keep_exact_prose() {
    let live = "\n  Contacts:   you=lead\n\tHolds: g123\nTurn started: 2026-12-04 13:53 UTC  ";
    let bullets = "[System context updated]\n- bullet one\n- bullet two";
    let long = format!("Contacts: you=lead\n{}", "x".repeat(140));
    let (sid, surface, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": live })),
            event(2, sid, "context_message", json!({ "content": bullets })),
            event(3, sid, "context_message", json!({ "content": long })),
        ]
    })
    .await;

    let long_preview = format!("Contacts: you=lead · {}…", "x".repeat(74));
    let cases = [
        (
            1,
            live,
            "Contacts: you=lead · Holds: g123 · Turn started: 2026-12-04 13:53 UTC",
        ),
        (
            2,
            bullets,
            "[System context updated] · - bullet one · - bullet two",
        ),
        (3, long.as_str(), long_preview.as_str()),
    ];
    for (seq, expected, preview) in cases {
        let id = format!("context-message-{sid}-{seq}");
        let body_id = format!("context-message-body-{sid}-{seq}");
        let node = find_collapsible(&surface.root, &id).unwrap();
        let UiNode::Collapsible {
            title,
            subtitle,
            icon,
            default_open,
            ..
        } = node
        else {
            panic!("expected collapsible node");
        };
        assert_eq!(title, "Context update");
        assert_eq!(subtitle.as_deref(), Some(preview));
        assert!(subtitle.as_deref().unwrap().chars().count() <= 96);
        assert_eq!(icon.as_deref(), Some("info"));
        assert!(!default_open);
        assert_eq!(find_selectable(node, &body_id), Some(expected));
    }
    let pos = [1, 2, 3].map(|seq| {
        raw.find(&format!("\"id\":\"context-message-{sid}-{seq}\""))
            .unwrap()
    });
    assert!(pos[0] < pos[1] && pos[1] < pos[2]);
}

#[tokio::test]
async fn full_replacement_prompt_is_plain_row_aligned_and_never_serializes_prompt_text() {
    let unix = format!("{REPLACEMENT_MARKER}\nSECRET_SYSTEM_PROMPT_UNIX");
    let crlf = format!("{REPLACEMENT_MARKER}\r\nSECRET_SYSTEM_PROMPT_CRLF");
    let (_, _, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": unix })),
            event(2, sid, "context_message", json!({ "content": crlf })),
        ]
    })
    .await;

    assert_eq!(raw.matches("System prompt updated").count(), 2);
    assert_eq!(raw.matches("\"width\":14").count(), 2);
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
    let (sid, surface, raw) = render_surface(|sid| {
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
        let id = format!("context-message-{sid}-{seq}");
        let body_id = format!("context-message-body-{sid}-{seq}");
        let node = find_collapsible(&surface.root, &id).unwrap();
        assert_eq!(find_selectable(node, &body_id), Some(expected.as_str()));
    }
}

#[tokio::test]
async fn compacted_event_is_plain_row_aligned_without_summary_or_disclosure() {
    let (_, _, raw) = render_surface(|sid| {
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
    assert!(raw.contains("\"width\":14"));
    assert!(!raw.contains("\"type\":\"collapsible\""));
    assert!(!raw.contains("SECRET_COMPACT_SUMMARY"));
    assert!(!raw.contains("SECRET_COMPACT_CONTENT"));
}

#[tokio::test]
async fn same_seq_context_disclosures_across_two_sessions_have_distinct_ids() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let first = start_child(&host, room_id, "alpha", &created.root_session.id).await;
    let second = start_child(&host, room_id, "beta", &created.root_session.id).await;
    let sid_a = &first.session.id;
    let sid_b = &second.session.id;
    assert_ne!(sid_a, sid_b);
    *host.session_events.lock().unwrap() = vec![
        event(1, sid_a, "context_message", json!({ "content": "ctx-a" })),
        event(1, sid_b, "context_message", json!({ "content": "ctx-b" })),
    ];

    host.set_selection(Some(room_id.as_str()), Some(sid_a.as_str()));
    let rendered_a = page(&host).await;
    host.set_selection(Some(room_id.as_str()), Some(sid_b.as_str()));
    let rendered_b = page(&host).await;

    let id_a = format!("\"id\":\"context-message-{sid_a}-1\"");
    let id_b = format!("\"id\":\"context-message-{sid_b}-1\"");
    let body_a = format!("\"id\":\"context-message-body-{sid_a}-1\"");
    let body_b = format!("\"id\":\"context-message-body-{sid_b}-1\"");
    assert!(rendered_a.contains(&id_a) && rendered_a.contains(&body_a));
    assert!(!rendered_a.contains(&id_b));
    assert!(rendered_b.contains(&id_b) && rendered_b.contains(&body_b));
    assert!(!rendered_b.contains(&id_a));
}

fn handoff_host(seq: u64, prefix_bytes: usize) -> FakeHost {
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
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
        })),
        ..FakeHost::default()
    }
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
        rendered
            .find(&format!("\"id\":\"context-message-{sid}-2\""))
            .unwrap(),
        rendered
            .find(&format!("\"id\":\"context-message-{sid}-3\""))
            .unwrap(),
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

    let feed_val = owner_call(&host, "render_ui", json!({ "slot": crate::ui_view::SLOT }))
        .await
        .unwrap();
    let feed_raw = serde_json::to_string(&feed_val).unwrap();
    assert!(!feed_raw.contains("Conversation compacted"));
    assert!(!feed_raw.contains("Context update"));
}
