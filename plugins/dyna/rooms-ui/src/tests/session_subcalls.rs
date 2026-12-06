use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord, EVENT_BOXED_SUBCALL};
use nacho_contracts::ui::{UiNode, UiSurface, UiTone};

use super::session_chat::event;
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

fn collapsible_children<'a>(root: &'a UiNode, id: &str) -> (&'a str, &'a [UiNode]) {
    let UiNode::Collapsible {
        title, children, ..
    } = find_collapsible(root, id).unwrap()
    else {
        unreachable!();
    };
    (title.as_str(), children.as_slice())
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

fn ok_subcall(seq: u64, sid: &str, run_id: &str, tool: &str, span: (i64, u64)) -> Value {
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

fn native_code_exec_result(
    seq: u64,
    sid: &str,
    call_id: &str,
    output: &str,
    run_id: Option<&str>,
) -> Value {
    let mut result = json!({ "ok": true, "output": output, "backend_used": "sandbox" });
    if let Some(id) = run_id
        && let Some(obj) = result.as_object_mut()
    {
        obj.insert("run_id".to_owned(), json!(id));
    }
    event(
        seq,
        sid,
        "tool_result",
        json!({ "call_id": call_id, "ok": true, "result": result }),
    )
}

fn acp_code_exec_result(
    seq: u64,
    sid: &str,
    call_id: &str,
    output: &str,
    run_id: Option<&str>,
) -> Value {
    let mut payload = json!({
        "call_id": call_id,
        "ok": true,
        "backend_used": "sandbox",
        "mcp_started_at_ms": 1_000,
        "mcp_finished_at_ms": 2_000,
        "result": { "ok": true, "output": output }
    });
    if let Some(id) = run_id
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("run_id".to_owned(), json!(id));
    }
    event(seq, sid, "tool_result", payload)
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
async fn two_code_exec_scripts_in_one_group_keep_subcalls_inside_own_tool_children() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "run two" })),
        code_exec_call(2, &sid, "ce_a"),
        ok_subcall(3, &sid, "j_a", "read_file", (1_100, 42)),
        ok_subcall(4, &sid, "j_a", "hostexec", (1_200, 1_200)),
        native_code_exec_result(5, &sid, "ce_a", "done a", Some("j_a")),
        code_exec_call(6, &sid, "ce_b"),
        ok_subcall(7, &sid, "j_b", "list_files", (2_500, 30)),
        native_code_exec_result(8, &sid, "ce_b", "done b", Some("j_b")),
        event(9, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (surface, raw) = render_session(&host).await;
    let (group_title, group_children) =
        collapsible_children(&surface.root, &format!("session-events-{sid}-2"));
    assert_eq!(group_title, "2 tool calls · 3 subcalls · 1.4s");
    assert_eq!(group_children.len(), 2);

    let (_, a_children) = collapsible_children(&surface.root, "tool-ce_a");
    assert_eq!(a_children.len(), 4);
    assert_subcall_row(
        &a_children[1],
        "eye",
        &[
            ("read_file", UiTone::Default, true),
            ("ok · 42ms", UiTone::Muted, false),
        ],
    );
    assert_subcall_row(
        &a_children[2],
        "terminal",
        &[
            ("hostexec", UiTone::Default, true),
            ("ok · 1.2s", UiTone::Muted, false),
        ],
    );

    let (_, b_children) = collapsible_children(&surface.root, "tool-ce_b");
    assert_eq!(b_children.len(), 3);
    assert_subcall_row(
        &b_children[1],
        "folder",
        &[
            ("list_files", UiTone::Default, true),
            ("ok · 30ms", UiTone::Muted, false),
        ],
    );
    assert!(!raw.contains("j_a") && !raw.contains("j_b"));
}

fn detached_bg_events(sid: &str) -> Vec<Value> {
    vec![
        event(1, sid, "user_message", json!({ "content": "start bg" })),
        code_exec_call(2, sid, "ce_bg"),
        ok_subcall(3, sid, "job_bg_a", "list_files", (1_100, 15)),
        acp_code_exec_result(
            4,
            sid,
            "ce_bg",
            "[job job_bg_a] moved to the background",
            Some("job_bg_a"),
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
        native_code_exec_result(9, sid, "ce_fg", "fg ok", Some("job_fg_b")),
        event(10, sid, "assistant_message", json!({ "content": "all done" })),
        ok_subcall(11, sid, "job_bg_a", "search_files", (5_100, 100)),
    ]
}

#[tokio::test]
async fn late_background_subcalls_stay_inside_script_a_tool_children_and_update_elapsed_across_reload() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = detached_bg_events(&sid);

    let (first, first_raw) = render_session(&host).await;
    let (bg_title, bg_group) =
        collapsible_children(&first.root, &format!("session-events-{sid}-2"));
    assert_eq!(bg_title, "1 tool call · 3 subcalls · 4.2s");
    assert_eq!(bg_group.len(), 1);

    let (_, bg_tool_children) = collapsible_children(&first.root, "tool-ce_bg");
    assert_eq!(bg_tool_children.len(), 5);
    assert_subcall_row(
        &bg_tool_children[2],
        "terminal",
        &[
            ("hostexec", UiTone::Default, true),
            ("ok · 200ms", UiTone::Muted, false),
        ],
    );
    assert_subcall_row(
        &bg_tool_children[3],
        "search",
        &[
            ("search_files", UiTone::Default, true),
            ("ok · 100ms", UiTone::Muted, false),
        ],
    );

    let (fg_title, _) = collapsible_children(&first.root, &format!("session-events-{sid}-6"));
    assert_eq!(fg_title, "1 tool call · 1 subcall · 30ms");
    let (_, fg_tool_children) = collapsible_children(&first.root, "tool-ce_fg");
    assert_eq!(fg_tool_children.len(), 3);
    assert_subcall_row(
        &fg_tool_children[1],
        "eye",
        &[
            ("read_file", UiTone::Default, true),
            ("ok · 30ms", UiTone::Muted, false),
        ],
    );

    let reply_pos = first_raw.find("all done").unwrap();
    assert!(!first_raw[reply_pos..].contains("search_files"));

    host.ui_state.session_events().clear();
    let (_, reloaded_raw) = render_session(&host).await;
    assert_eq!(reloaded_raw, first_raw);
}

#[tokio::test]
async fn spoofed_output_absent_and_ambiguous_run_bindings_claim_zero_subcalls() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        code_exec_call(1, &sid, "ce_spoof"),
        native_code_exec_result(2, &sid, "ce_spoof", "[job j_other] fake output", None),
        ok_subcall(3, &sid, "j_other", "spoofed_tool", (1_000, 10)),
        code_exec_call(4, &sid, "ce_dup_1"),
        native_code_exec_result(5, &sid, "ce_dup_1", "ok", Some("j_dup")),
        code_exec_call(6, &sid, "ce_dup_2"),
        native_code_exec_result(7, &sid, "ce_dup_2", "ok", Some("j_dup")),
        ok_subcall(8, &sid, "j_dup", "ambiguous_tool", (2_000, 20)),
        event(
            9,
            &sid,
            "tool_call",
            json!({
                "call_id": "rc_1",
                "name": "run_command",
                "arguments": { "command": "echo hi" }
            }),
        ),
        native_code_exec_result(10, &sid, "rc_1", "hi", Some("j_non_code_exec")),
        ok_subcall(11, &sid, "j_non_code_exec", "non_code_exec_subcall", (3_000, 15)),
        event(12, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (_, raw) = render_session(&host).await;
    assert!(!raw.contains("spoofed_tool"));
    assert!(!raw.contains("ambiguous_tool"));
    assert!(!raw.contains("non_code_exec_subcall"));
    assert_eq!(raw.matches("\"width\":36").count(), 0);
}

#[tokio::test]
async fn error_denied_and_malformed_subcalls_render_inside_tool_and_skip_invalid() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        code_exec_call(1, &sid, "ce1"),
        event(2, &sid, EVENT_BOXED_SUBCALL, Value::Null),
        event(
            3,
            &sid,
            EVENT_BOXED_SUBCALL,
            json!({
                "run_id": "j_err", "subcall_id": "s_bad", "tool": "forged_bad",
                "outcome": "failed", "started_at_ms": 1, "finished_at_ms": 2, "duration_ms": 1
            }),
        ),
        subcall_event(
            4,
            &sid,
            SubcallSpec {
                run_id: "j_err", subcall_id: "sub_err", tool: "write_file",
                outcome: BoxedSubcallOutcome::Error, started_at_ms: 1_000, duration_ms: 18,
            },
        ),
        subcall_event(
            5,
            &sid,
            SubcallSpec {
                run_id: "j_err", subcall_id: "sub_deny", tool: "post",
                outcome: BoxedSubcallOutcome::Denied, started_at_ms: 1_020, duration_ms: 0,
            },
        ),
        native_code_exec_result(6, &sid, "ce1", "ok", Some("j_err")),
        event(7, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (surface, raw) = render_session(&host).await;
    assert!(!raw.contains("forged_bad"));
    let (_, children) = collapsible_children(&surface.root, "tool-ce1");
    assert_subcall_row(&children[1], "file-pen-line", &[("write_file", UiTone::Danger, true), ("error · 18ms", UiTone::Danger, false)]);
    assert_subcall_row(&children[2], "terminal", &[("post", UiTone::Danger, true), ("denied", UiTone::Danger, false)]);

    let feed_val = owner_call(&host, "render_ui", json!({ "slot": crate::ui_view::SLOT })).await.unwrap();
    let feed_raw = serde_json::to_string(&feed_val).unwrap();
    assert!(!feed_raw.contains("write_file") && !feed_raw.contains("forged_bad"));
}
