use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord, EVENT_BOXED_SUBCALL};
use nacho_contracts::ui::{UiNode, UiSurface, UiTone};

use super::session_chat::{event, page};
use super::*;

struct SubcallSpec<'a> {
    subcall_id: &'a str,
    tool: &'a str,
    outcome: BoxedSubcallOutcome,
    summary: &'a str,
    duration_ms: u64,
}

async fn setup_lead(host: &FakeHost) -> (String, String) {
    let created = setup_room(host).await;
    let room_id = created.room.id;
    let lead = start_child(host, &room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    (room_id, sid)
}

async fn render_session(host: &FakeHost) -> (UiSurface, String) {
    let value = owner_call(host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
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

fn collect_rich_texts<'a>(node: &'a UiNode, out: &mut Vec<(&'a str, UiTone, bool)>) {
    match node {
        UiNode::RichText {
            value, tone, mono, ..
        } => out.push((value.as_str(), *tone, *mono)),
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

fn subcall_event(seq: u64, sid: &str, spec: SubcallSpec<'_>) -> Value {
    let record = BoxedSubcallRecord {
        run_id: "j1".to_owned(),
        subcall_id: spec.subcall_id.to_owned(),
        tool: spec.tool.to_owned(),
        outcome: spec.outcome,
        summary: spec.summary.to_owned(),
        started_at_ms: 1_000,
        finished_at_ms: 1_000 + i64::try_from(spec.duration_ms).unwrap_or(0),
        duration_ms: spec.duration_ms,
        error_code: None,
        file_path: None,
    };
    event(seq, sid, EVENT_BOXED_SUBCALL, encode(&record).unwrap())
}

fn code_exec_pair(call_seq: u64, result_seq: u64, sid: &str) -> [Value; 2] {
    [
        event(
            call_seq,
            sid,
            "tool_call",
            json!({
                "call_id": "ce1",
                "name": "code_exec",
                "arguments": { "description": "run workflow", "language": "js", "code": "return 1;" }
            }),
        ),
        event(
            result_seq,
            sid,
            "tool_result",
            json!({
                "call_id": "ce1",
                "ok": true,
                "mcp_started_at_ms": 1_000,
                "mcp_finished_at_ms": 2_500,
                "result": { "ok": true, "output": "ok" }
            }),
        ),
    ]
}

fn assert_row_texts(node: &UiNode, expected_icon: &str, expected: &[(&str, UiTone, bool)]) {
    let mut texts = Vec::new();
    collect_rich_texts(node, &mut texts);
    assert_eq!(texts.as_slice(), expected);
    assert!(
        serde_json::to_string(node)
            .unwrap()
            .contains(&format!("\"name\":\"{expected_icon}\""))
    );
}

fn ok_subcall(seq: u64, sid: &str, tool: &str, summary: &str, duration_ms: u64) -> Value {
    let subcall_id = format!("sub_{seq}");
    subcall_event(
        seq,
        sid,
        SubcallSpec {
            subcall_id: &subcall_id,
            tool,
            outcome: BoxedSubcallOutcome::Ok,
            summary,
            duration_ms,
        },
    )
}

#[tokio::test]
async fn code_exec_and_subcalls_fold_together_without_inflating_tool_call_count() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let [ce_call, ce_res] = code_exec_pair(2, 5, &sid);
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "check repo" })),
        ce_call,
        ok_subcall(3, &sid, "read_file", "src/lib.rs", 42),
        ok_subcall(4, &sid, "hostexec", "hostexec", 1_200),
        ce_res,
        event(6, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (surface, _) = render_session(&host).await;
    let UiNode::Collapsible {
        title,
        trailing,
        children,
        ..
    } = find_collapsible(&surface.root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "1 tool call · 1.5s");
    assert_eq!(trailing, &None);
    assert_eq!(children.len(), 3);
    assert_row_texts(
        &children[1],
        "eye",
        &[
            ("read_file", UiTone::Default, true),
            ("src/lib.rs", UiTone::Muted, false),
            ("ok · 42ms", UiTone::Muted, false),
        ],
    );
    assert_row_texts(
        &children[2],
        "terminal",
        &[
            ("hostexec", UiTone::Default, true),
            ("ok · 1.2s", UiTone::Muted, false),
        ],
    );
}

#[tokio::test]
async fn post_background_handoff_subcalls_fold_in_quiet_run_and_persist_across_reload() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let [ce_call, ce_res] = code_exec_pair(2, 3, &sid);
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "start job" })),
        ce_call,
        ce_res,
        event(
            4,
            &sid,
            "assistant_message",
            json!({ "content": "Running in the background." }),
        ),
        ok_subcall(5, &sid, "list_files", "listed 12 files", 15),
        ok_subcall(6, &sid, "search_files", "3 matches", 28),
        ok_subcall(7, &sid, "hostexec", "hostexec done (op_7)", 90),
    ];

    let (first, first_raw) = render_session(&host).await;
    let UiNode::Collapsible {
        title,
        icon,
        tone,
        children,
        ..
    } = find_collapsible(&first.root, &format!("session-events-{sid}-5")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "3 events · hostexec · done (op_7)");
    assert_eq!(icon.as_deref(), Some("info"));
    assert_eq!(*tone, UiTone::Muted);
    assert_eq!(children.len(), 3);

    host.ui_state.session_events().clear();
    let (_, reloaded_raw) = render_session(&host).await;
    assert_eq!(reloaded_raw, first_raw);
}

#[tokio::test]
async fn failed_and_denied_subcalls_render_danger_tone_and_status_labels() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        subcall_event(
            1,
            &sid,
            SubcallSpec {
                subcall_id: "sub_fail",
                tool: "write_file",
                outcome: BoxedSubcallOutcome::Failed,
                summary: "disk full",
                duration_ms: 18,
            },
        ),
        subcall_event(
            2,
            &sid,
            SubcallSpec {
                subcall_id: "sub_deny",
                tool: "post",
                outcome: BoxedSubcallOutcome::Denied,
                summary: "tool 'post' is excluded",
                duration_ms: 0,
            },
        ),
    ];

    let (surface, _) = render_session(&host).await;
    let mut texts = Vec::new();
    collect_rich_texts(&surface.root, &mut texts);
    assert!(texts.contains(&("write_file", UiTone::Danger, true)));
    assert!(texts.contains(&("disk full", UiTone::Muted, false)));
    assert!(texts.contains(&("failed · 18ms", UiTone::Danger, false)));
    assert!(texts.contains(&("post", UiTone::Danger, true)));
    assert!(texts.contains(&("tool 'post' is excluded", UiTone::Muted, false)));
    assert!(texts.contains(&("denied", UiTone::Danger, false)));
}

fn malformed_payloads() -> Vec<Value> {
    vec![
        Value::Null,
        json!("forged-string"),
        json!({
            "run_id": "  ", "subcall_id": "sub_1", "tool": "forged-blank-run",
            "outcome": "ok", "summary": "bad", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
        json!({
            "run_id": "j1", "subcall_id": "", "tool": "forged-blank-id",
            "outcome": "ok", "summary": "bad", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
        json!({
            "run_id": "j1", "subcall_id": "sub_2", "tool": " \t ",
            "outcome": "ok", "summary": "forged-blank-tool", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
        json!({
            "run_id": "j1", "subcall_id": "sub_3", "tool": "forged-bad-outcome",
            "outcome": "unknown", "summary": "bad", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
    ]
}

#[tokio::test]
async fn malformed_boxed_subcall_payloads_are_skipped_and_room_feed_is_unaffected() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let mut events: Vec<Value> = malformed_payloads()
        .into_iter()
        .enumerate()
        .map(|(idx, payload)| event(idx as u64 + 1, &sid, EVENT_BOXED_SUBCALL, payload))
        .collect();
    events.push(subcall_event(
        10,
        &sid,
        SubcallSpec {
            subcall_id: "sub_ok",
            tool: "read_file",
            outcome: BoxedSubcallOutcome::Ok,
            summary: "valid-subcall",
            duration_ms: 12,
        },
    ));
    *host.session_events.lock().unwrap() = events;

    let session_raw = page(&host).await;
    assert!(session_raw.contains("valid-subcall"));
    assert_eq!(session_raw.matches("\"width\":14").count(), 1);
    for forged in [
        "forged-string",
        "forged-blank-run",
        "forged-blank-id",
        "forged-blank-tool",
        "forged-bad-outcome",
    ] {
        assert!(!session_raw.contains(forged), "leaked {forged}");
    }

    let feed_val = owner_call(&host, "render_ui", json!({ "slot": crate::ui_view::SLOT }))
        .await
        .unwrap();
    let feed_raw = serde_json::to_string(&feed_val).unwrap();
    assert!(!feed_raw.contains("valid-subcall"));
    assert!(!feed_raw.contains("forged-"));
}

#[tokio::test]
async fn subcall_summary_strips_tool_prefix_truncates_at_96_chars_and_uses_11px_mono_centered() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let long_summary = format!("prefix {}", "a".repeat(120));
    *host.session_events.lock().unwrap() = vec![
        ok_subcall(1, &sid, "hostexec", "hostexec done (op_01M96HEALTH)", 34),
        ok_subcall(2, &sid, "read_file", &long_summary, 9),
    ];

    let (surface, raw) = render_session(&host).await;
    let mut texts = Vec::new();
    collect_rich_texts(&surface.root, &mut texts);
    assert!(texts.contains(&("hostexec", UiTone::Default, true)));
    assert!(texts.contains(&("done (op_01M96HEALTH)", UiTone::Muted, false)));
    assert!(!raw.contains("hostexec done (op_01M96HEALTH)"));

    let expected_truncated = format!("prefix {}…", "a".repeat(88));
    assert_eq!(expected_truncated.chars().count(), 96);
    assert!(texts.contains(&(expected_truncated.as_str(), UiTone::Muted, false)));
    assert!(raw.contains("\"size_px\":11"));
    assert!(raw.contains("\"align\":\"center\""));
}
