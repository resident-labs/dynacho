use dyna_room::handoff::{HandoffMark, HandoffMarkersReq, HandoffMarkersRes, compose_inline};
use nacho_contracts::ui::{DiffLine, DiffLineKind, UiNode, UiSurface};

use super::session_chat::{event, page};
use super::*;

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
async fn reworded_and_headerless_unified_diffs_render_in_diff_view() {
    let body = concat!(
        "@@ -1,3 +1,3 @@\n",
        "  unchanged indented line\n",
        "----\n",
        "++++\n",
        "@@ -10,1 +10,2 @@\n",
        "-old line\n",
        "+  new line with   spaces\n",
        "+https://example.test/very-long-unbroken-segment-for-horizontal-scroll-check"
    );
    let reworded = format!("[Prompt rules changed]\n{body}");
    let (sid, surface, _) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": reworded })),
            event(2, sid, "context_message", json!({ "content": body })),
        ]
    })
    .await;

    for (seq, expected_title, expected_path) in [
        (
            1,
            "Prompt rules changed · +3 \u{2212}2",
            "Prompt rules changed",
        ),
        (2, "Context update · +3 \u{2212}2", "Context update"),
    ] {
        let id = format!("context-message-{sid}-{seq}");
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
        assert_eq!(title, expected_title);
        assert_eq!(subtitle, &None);
        assert_eq!(icon.as_deref(), Some("file-diff"));
        assert!(!default_open);
        let UiNode::DiffView {
            path,
            additions,
            deletions,
            lines,
        } = &children[0]
        else {
            panic!("expected DiffView child");
        };
        assert_eq!(path, expected_path);
        assert_eq!((*additions, *deletions), (3, 2));
        assert_eq!(lines, &expected_diff_lines());
    }
}

#[tokio::test]
async fn unknown_bracket_titles_and_small_replacements_expand_with_producer_words() {
    let notice = "[Workspace notice]\n  line one\n\tline two  ";
    let small_replacement = "[Your current instructions. They replace the system prompt at the start of this conversation.]\nshort instructions";
    let headerless = format!("Contacts: you=lead\n{}", "x".repeat(140));
    let (sid, surface, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": notice })),
            event(
                2,
                sid,
                "context_message",
                json!({ "content": small_replacement }),
            ),
            event(3, sid, "context_message", json!({ "content": headerless })),
        ]
    })
    .await;

    let long_title = format!("Context update · Contacts: you=lead · {}…", "x".repeat(74));
    let cases = [
        (1, notice, "Workspace notice"),
        (
            2,
            small_replacement,
            "Your current instructions. They replace the system prompt at the start of this conversation.",
        ),
        (3, headerless.as_str(), long_title.as_str()),
    ];
    for (seq, expected, expected_title) in cases {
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
        assert_eq!(title, expected_title);
        assert_eq!(subtitle, &None);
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
async fn malformed_hunks_fall_back_to_selectable_text_not_diff_view() {
    let bad_header = "[Custom diff]\n@@ -bad +hunk @@\n-old\n+new";
    let bad_body = "@@ -1,1 +1,1 @@\nprose without sign\n+new";
    let no_changes = "[Diff note]\n@@ -1,1 +1,1 @@\n unchanged";
    let (sid, surface, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": bad_header })),
            event(2, sid, "context_message", json!({ "content": bad_body })),
            event(3, sid, "context_message", json!({ "content": no_changes })),
        ]
    })
    .await;

    assert!(!raw.contains("\"type\":\"diff_view\""));
    for (seq, expected) in [(1, bad_header), (2, bad_body), (3, no_changes)] {
        let id = format!("context-message-{sid}-{seq}");
        let body_id = format!("context-message-body-{sid}-{seq}");
        let node = find_collapsible(&surface.root, &id).unwrap();
        assert_eq!(find_selectable(node, &body_id), Some(expected));
    }
}

#[tokio::test]
async fn oversized_bodies_and_huge_first_lines_render_plain_rows_without_leaking_text() {
    let exact_16k = "a".repeat(16 * 1024);
    let over_16k_body = format!("SECRET_OVER_BODY_{}", "b".repeat(16 * 1024 - 16));
    assert_eq!(over_16k_body.len(), 16 * 1024 + 1);
    let over_with_header = format!("[Large producer payload]\n{over_16k_body}");
    let huge_bracket_line = format!("[SECRET_HUGE_FIRST_LINE_{}]", "c".repeat(16 * 1024));
    let (sid, surface, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "context_message", json!({ "content": exact_16k })),
            event(
                2,
                sid,
                "context_message",
                json!({ "content": over_with_header }),
            ),
            event(
                3,
                sid,
                "context_message",
                json!({ "content": over_16k_body }),
            ),
            event(
                4,
                sid,
                "context_message",
                json!({ "content": huge_bracket_line }),
            ),
        ]
    })
    .await;

    let exact_node = find_collapsible(&surface.root, &format!("context-message-{sid}-1")).unwrap();
    assert_eq!(
        find_selectable(exact_node, &format!("context-message-body-{sid}-1")),
        Some(exact_16k.as_str())
    );
    assert!(find_collapsible(&surface.root, &format!("context-message-{sid}-2")).is_none());
    assert!(find_collapsible(&surface.root, &format!("context-message-{sid}-3")).is_none());
    assert!(find_collapsible(&surface.root, &format!("context-message-{sid}-4")).is_none());
    let mut texts = Vec::new();
    collect_rich_texts(&surface.root, &mut texts);
    assert!(texts.contains(&"Large producer payload · 17 KB"));
    assert_eq!(
        texts
            .iter()
            .filter(|&&t| t == "Context update · 17 KB")
            .count(),
        2
    );
    assert_eq!(raw.matches("\"width\":14").count(), 3);
    assert!(!raw.contains("SECRET_OVER_BODY_"));
    assert!(!raw.contains("SECRET_HUGE_FIRST_LINE_"));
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

fn collect_rich_texts<'a>(node: &'a UiNode, out: &mut Vec<&'a str>) {
    match node {
        UiNode::RichText { value, .. } => out.push(value.as_str()),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Collapsible { children, .. } => {
            for child in children {
                collect_rich_texts(child, out);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn activity_events_render_producer_text_verbatim_as_plain_info_rows() {
    let short_label = "Job cargo-test-42 started";
    let literal_markdown = "Job lint-7 finished with **bold** and [literal](https://example.test)";
    let long_label = "Job build-release-20261204 exited 0 for https://example.test/runs/0123456789abcdef0123456789abcdef/artifacts/dyna_rooms_ui.wasm with long wrapping text";
    let (_, surface, raw) = render_surface(|sid| {
        vec![
            event(
                1,
                sid,
                "activity",
                json!({ "text": short_label, "extra": "SECRET_ACTIVITY_EXTRA" }),
            ),
            event(2, sid, "activity", json!({ "text": literal_markdown })),
            event(3, sid, "activity", json!({ "text": long_label })),
        ]
    })
    .await;

    let mut texts = Vec::new();
    collect_rich_texts(&surface.root, &mut texts);
    assert!(texts.contains(&short_label));
    assert!(texts.contains(&literal_markdown));
    assert!(texts.contains(&long_label));
    assert_eq!(raw.matches("\"width\":14").count(), 3);
    assert_eq!(raw.matches("\"name\":\"info\"").count(), 3);
    assert!(!raw.contains("\"type\":\"markdown\""));
    assert!(!raw.contains("SECRET_ACTIVITY_EXTRA"));
    let pos = [short_label, literal_markdown, long_label]
        .map(|s| texts.iter().position(|&t| t == s).unwrap());
    assert!(pos[0] < pos[1] && pos[1] < pos[2]);
}

#[tokio::test]
async fn interleaved_activity_after_assistant_preserves_order_and_copy_action() {
    let before_tools = "Job build-42 started";
    let before_assistant = "Job build-42 running (12s)";
    let after_assistant = "Job build-42 exited 0";
    let (_, _, raw) = render_surface(|sid| {
        vec![
            event(1, sid, "user_message", json!({ "content": "run checks" })),
            event(2, sid, "activity", json!({ "text": before_tools })),
            event(
                3,
                sid,
                "tool_call",
                json!({ "call_id": "c1", "name": "run_command", "arguments": { "command": "ls" } }),
            ),
            event(
                4,
                sid,
                "tool_result",
                json!({ "call_id": "c1", "result": { "ok": true, "output": "ok" } }),
            ),
            event(5, sid, "activity", json!({ "text": before_assistant })),
            event(
                6,
                sid,
                "assistant_message",
                json!({ "content": "Waiting on the background check." }),
            ),
            event(7, sid, "activity", json!({ "text": after_assistant })),
        ]
    })
    .await;

    let positions = [
        raw.find("\"id\":\"user-1\"").unwrap(),
        raw.find(before_tools).unwrap(),
        raw.find("\"id\":\"tool-c1\"").unwrap(),
        raw.find(before_assistant).unwrap(),
        raw.find("\"id\":\"assistant-6\"").unwrap(),
        raw.find(after_assistant).unwrap(),
    ];
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(raw.contains("\"id\":\"msg-copy-6\""));
}

#[tokio::test]
async fn activity_events_isolate_two_sessions() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let first = start_child(&host, room_id, "alpha", &created.root_session.id).await;
    let second = start_child(&host, room_id, "beta", &created.root_session.id).await;
    let sid_a = &first.session.id;
    let sid_b = &second.session.id;
    assert_ne!(sid_a, sid_b);
    *host.session_events.lock().unwrap() = vec![
        event(
            1,
            sid_a,
            "activity",
            json!({ "text": "Job alpha-1 started" }),
        ),
        event(
            1,
            sid_b,
            "activity",
            json!({ "text": "Job beta-2 exited 1" }),
        ),
    ];

    host.set_selection(Some(room_id.as_str()), Some(sid_a.as_str()));
    let rendered_a = page(&host).await;
    host.set_selection(Some(room_id.as_str()), Some(sid_b.as_str()));
    let rendered_b = page(&host).await;

    assert!(rendered_a.contains("Job alpha-1 started"));
    assert!(!rendered_a.contains("Job beta-2 exited 1"));
    assert!(rendered_b.contains("Job beta-2 exited 1"));
    assert!(!rendered_b.contains("Job alpha-1 started"));
}

#[tokio::test]
async fn malformed_blank_and_forged_activity_payloads_are_skipped_and_room_feed_is_unchanged() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = vec![
        event(1, sid, "activity", json!({})),
        event(2, sid, "activity", Value::Null),
        event(3, sid, "activity", json!("forged-raw-string")),
        event(4, sid, "activity", json!({ "text": null })),
        event(5, sid, "activity", json!({ "text": 42 })),
        event(6, sid, "activity", json!({ "text": ["forged-array"] })),
        event(
            7,
            sid,
            "activity",
            json!({ "text": { "nested": "forged-object" } }),
        ),
        event(
            8,
            sid,
            "activity",
            json!({ "content": "forged-wrong-field" }),
        ),
        event(9, sid, "activity", json!({ "text": "" })),
        event(10, sid, "activity", json!({ "text": "   \n\t " })),
        event(
            11,
            sid,
            "job_started",
            json!({ "text": "forged-unknown-kind" }),
        ),
        event(
            12,
            sid,
            "activity",
            json!({ "text": "Job check-9 finished" }),
        ),
    ];

    let session_raw = page(&host).await;
    assert!(session_raw.contains("Job check-9 finished"));
    assert_eq!(session_raw.matches("\"width\":14").count(), 1);
    for forged in [
        "forged-raw-string",
        "forged-array",
        "forged-object",
        "forged-wrong-field",
        "forged-unknown-kind",
    ] {
        assert!(!session_raw.contains(forged), "leaked {forged}");
    }

    let feed_val = owner_call(&host, "render_ui", json!({ "slot": crate::ui_view::SLOT }))
        .await
        .unwrap();
    let feed_raw = serde_json::to_string(&feed_val).unwrap();
    assert!(!feed_raw.contains("Job check-9 finished"));
    assert!(!feed_raw.contains("forged-"));
}
