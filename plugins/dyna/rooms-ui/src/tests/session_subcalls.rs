use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord, EVENT_BOXED_SUBCALL};
use nacho_contracts::ui::{UiNode, UiSurface, UiTone};

use super::session_chat::{event, page};
use super::*;

struct SubcallSpec<'a> {
    run_id: &'a str,
    subcall_id: &'a str,
    tool: &'a str,
    outcome: BoxedSubcallOutcome,
    started_at_ms: i64,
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
        run_id: spec.run_id.to_owned(),
        subcall_id: spec.subcall_id.to_owned(),
        tool: spec.tool.to_owned(),
        outcome: spec.outcome,
        started_at_ms: spec.started_at_ms,
        finished_at_ms: spec.started_at_ms + i64::try_from(spec.duration_ms).unwrap_or(0),
        duration_ms: spec.duration_ms,
    };
    event(seq, sid, EVENT_BOXED_SUBCALL, encode(&record).unwrap())
}

fn ok_subcall(
    seq: u64,
    sid: &str,
    run_id: &str,
    tool: &str,
    span: (i64, u64),
) -> Value {
    let subcall_id = format!("sub_{seq}");
    subcall_event(
        seq,
        sid,
        SubcallSpec {
            run_id,
            subcall_id: &subcall_id,
            tool,
            outcome: BoxedSubcallOutcome::Ok,
            started_at_ms: span.0,
            duration_ms: span.1,
        },
    )
}

fn code_exec_call(seq: u64, sid: &str, call_id: &str) -> Value {
    event(
        seq,
        sid,
        "tool_call",
        json!({
            "call_id": call_id,
            "name": "code_exec",
            "arguments": { "description": "run workflow", "language": "js", "code": "return 1;" }
        }),
    )
}

fn code_exec_result(
    seq: u64,
    sid: &str,
    call_id: &str,
    output: &str,
    mcp_span: (u64, u64),
) -> Value {
    event(
        seq,
        sid,
        "tool_result",
        json!({
            "call_id": call_id,
            "ok": true,
            "mcp_started_at_ms": mcp_span.0,
            "mcp_finished_at_ms": mcp_span.1,
            "result": { "ok": true, "output": output }
        }),
    )
}

fn assert_subcall_row(node: &UiNode, expected_icon: &str, expected: &[(&str, UiTone, bool)]) {
    let mut texts = Vec::new();
    collect_rich_texts(node, &mut texts);
    assert_eq!(texts.as_slice(), expected);
    let serialized = serde_json::to_string(node).unwrap();
    assert!(serialized.contains(&format!("\"name\":\"{expected_icon}\"")));
    assert!(serialized.contains("\"width\":36"));
    assert!(serialized.contains("\"size_px\":11"));
}

#[tokio::test]
async fn subcalls_nest_indented_under_code_exec_without_job_ids_or_floating_after_reply() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "check repo" })),
        code_exec_call(2, &sid, "ce1"),
        ok_subcall(3, &sid, "j_run_1", "read_file", (1_100, 42)),
        ok_subcall(4, &sid, "j_run_1", "hostexec", (1_200, 1_200)),
        code_exec_result(5, &sid, "ce1", "ok", (1_000, 2_500)),
        event(6, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (surface, raw) = render_session(&host).await;
    let UiNode::Collapsible {
        title,
        trailing,
        children,
        ..
    } = find_collapsible(&surface.root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "1 tool call · 2 subcalls · 1.5s");
    assert_eq!(trailing, &None);
    assert_eq!(children.len(), 3);
    assert_subcall_row(
        &children[1],
        "eye",
        &[
            ("read_file", UiTone::Default, true),
            ("ok · 42ms", UiTone::Muted, false),
        ],
    );
    assert_subcall_row(
        &children[2],
        "terminal",
        &[
            ("hostexec", UiTone::Default, true),
            ("ok · 1.2s", UiTone::Muted, false),
        ],
    );
    assert!(!raw.contains("j_run_1"));
}

fn detached_bg_events(sid: &str) -> Vec<Value> {
    vec![
        event(1, sid, "user_message", json!({ "content": "start bg" })),
        code_exec_call(2, sid, "ce_bg"),
        ok_subcall(3, sid, "job_bg_a", "list_files", (1_100, 15)),
        code_exec_result(
            4,
            sid,
            "ce_bg",
            "[job job_bg_a] moved to the background",
            (1_000, 2_000),
        ),
        event(
            5,
            sid,
            "assistant_message",
            json!({ "content": "Running in the background." }),
        ),
        code_exec_call(6, sid, "ce_fg"),
        ok_subcall(7, sid, "job_bg_a", "hostexec", (5_000, 200)),
        ok_subcall(8, sid, "job_fg_b", "read_file", (4_100, 30)),
        code_exec_result(9, sid, "ce_fg", "fg ok", (4_000, 5_500)),
        event(10, sid, "assistant_message", json!({ "content": "all done" })),
        ok_subcall(11, sid, "job_bg_a", "search_files", (5_100, 100)),
    ]
}

#[tokio::test]
async fn detached_background_subcalls_route_back_to_parent_fold_and_update_header_across_reload() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = detached_bg_events(&sid);

    let (first, first_raw) = render_session(&host).await;
    let UiNode::Collapsible {
        title: bg_title,
        children: bg_children,
        ..
    } = find_collapsible(&first.root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(bg_title, "1 tool call · 3 subcalls · 4.2s");
    assert_eq!(bg_children.len(), 4);
    assert_subcall_row(
        &bg_children[2],
        "terminal",
        &[
            ("hostexec", UiTone::Default, true),
            ("ok · 200ms", UiTone::Muted, false),
        ],
    );
    assert_subcall_row(
        &bg_children[3],
        "search",
        &[
            ("search_files", UiTone::Default, true),
            ("ok · 100ms", UiTone::Muted, false),
        ],
    );

    let UiNode::Collapsible {
        title: fg_title,
        children: fg_children,
        ..
    } = find_collapsible(&first.root, &format!("session-events-{sid}-6")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(fg_title, "1 tool call · 1 subcall · 1.5s");
    assert_eq!(fg_children.len(), 2);
    assert_subcall_row(
        &fg_children[1],
        "eye",
        &[
            ("read_file", UiTone::Default, true),
            ("ok · 30ms", UiTone::Muted, false),
        ],
    );

    assert!(!first_raw.contains("job_fg_b"));
    let reply_pos = first_raw.find("all done").unwrap();
    assert!(!first_raw[reply_pos..].contains("search_files"));

    host.ui_state.session_events().clear();
    let (_, reloaded_raw) = render_session(&host).await;
    assert_eq!(reloaded_raw, first_raw);
}

#[tokio::test]
async fn error_and_denied_subcalls_render_danger_tone_and_status_labels() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        code_exec_call(1, &sid, "ce1"),
        subcall_event(
            2,
            &sid,
            SubcallSpec {
                run_id: "j_err",
                subcall_id: "sub_err",
                tool: "write_file",
                outcome: BoxedSubcallOutcome::Error,
                started_at_ms: 1_000,
                duration_ms: 18,
            },
        ),
        subcall_event(
            3,
            &sid,
            SubcallSpec {
                run_id: "j_err",
                subcall_id: "sub_deny",
                tool: "post",
                outcome: BoxedSubcallOutcome::Denied,
                started_at_ms: 1_020,
                duration_ms: 0,
            },
        ),
        code_exec_result(4, &sid, "ce1", "ok", (1_000, 1_100)),
        event(5, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (surface, _) = render_session(&host).await;
    let UiNode::Collapsible { children, .. } =
        find_collapsible(&surface.root, &format!("session-events-{sid}-1")).unwrap()
    else {
        unreachable!();
    };
    assert_subcall_row(
        &children[1],
        "file-pen-line",
        &[
            ("write_file", UiTone::Danger, true),
            ("error · 18ms", UiTone::Danger, false),
        ],
    );
    assert_subcall_row(
        &children[2],
        "terminal",
        &[
            ("post", UiTone::Danger, true),
            ("denied", UiTone::Danger, false),
        ],
    );
}

fn malformed_payloads() -> Vec<Value> {
    vec![
        Value::Null,
        json!("forged-string"),
        json!({
            "run_id": "  ", "subcall_id": "sub_1", "tool": "forged-blank-run",
            "outcome": "ok", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
        json!({
            "run_id": "j1", "subcall_id": "", "tool": "forged-blank-id",
            "outcome": "ok", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
        json!({
            "run_id": "j1", "subcall_id": "sub_2", "tool": " \t ",
            "outcome": "ok", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
        json!({
            "run_id": "j1", "subcall_id": "sub_3", "tool": "forged-bad-outcome",
            "outcome": "failed", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
        }),
    ]
}

#[tokio::test]
async fn malformed_and_orphan_subcalls_are_skipped_and_room_feed_is_unaffected() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let mut events: Vec<Value> = malformed_payloads()
        .into_iter()
        .enumerate()
        .map(|(idx, payload)| event(idx as u64 + 1, &sid, EVENT_BOXED_SUBCALL, payload))
        .collect();
    events.push(ok_subcall(10, &sid, "j_orphan", "orphan_tool", (1_000, 12)));
    events.push(code_exec_call(11, &sid, "ce1"));
    events.push(ok_subcall(12, &sid, "j_valid", "read_file", (1_100, 12)));
    events.push(code_exec_result(13, &sid, "ce1", "ok", (1_000, 1_200)));
    *host.session_events.lock().unwrap() = events;

    let session_raw = page(&host).await;
    assert!(session_raw.contains("read_file"));
    assert_eq!(session_raw.matches("\"width\":36").count(), 1);
    for skipped in [
        "forged-string",
        "forged-blank-run",
        "forged-blank-id",
        "forged-blank-tool",
        "forged-bad-outcome",
        "orphan_tool",
        "j_orphan",
        "j_valid",
    ] {
        assert!(!session_raw.contains(skipped), "leaked {skipped}");
    }

    let feed_val = owner_call(&host, "render_ui", json!({ "slot": crate::ui_view::SLOT }))
        .await
        .unwrap();
    let feed_raw = serde_json::to_string(&feed_val).unwrap();
    assert!(!feed_raw.contains("read_file"));
    assert!(!feed_raw.contains("forged-"));
}
