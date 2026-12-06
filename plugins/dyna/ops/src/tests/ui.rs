use super::*;

fn render_details(
    host: &FakeHost,
    room_id: &str,
) -> Result<nacho_contracts::ui::UiSurface, HostError> {
    call(
        host,
        "render_ui",
        json!({ "slot": "room_details", "room_id": room_id, "session_id": "root" }),
    )
    .and_then(decode)
}

fn ui_action(
    host: &FakeHost,
    action: &str,
    payload: Value,
) -> Result<nacho_contracts::ui::UiActionRes, HostError> {
    let req = json!({
        "surface_id": "dyna.ops.requests-row",
        "plugin_id": "dyna.ops",
        "service": "service.dyna_ops",
        "action_id": action,
        "payload": payload,
    });
    call(host, "ui_action", req).and_then(decode)
}

fn find<'a>(node: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
    if node[key] == value {
        return Some(node);
    }
    match node {
        Value::Array(items) => items.iter().find_map(|item| find(item, key, value)),
        Value::Object(fields) => fields.values().find_map(|item| find(item, key, value)),
        _ => None,
    }
}

fn heading_items(tree: &Value) -> &Vec<Value> {
    tree["root"]["children"][0]["children"][0]["children"]
        .as_array()
        .unwrap()
}

fn pending_count(host: &FakeHost, room_id: &str) -> Value {
    let tree = encode(&render_details(host, room_id).unwrap()).unwrap();
    heading_items(&tree)[1]["value"].clone()
}

fn submit_owner_op(host: &FakeHost, room_id: &str, summary: &str) -> OpSubmitRes {
    decode(
        call(
            host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
                "kind": "session.start",
                "room_id": room_id,
                "actor": {"kind": "session", "session": "worker"},
                "summary": summary,
                "class": "owner",
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap()
}

fn ask_root_question(host: &FakeHost, room_id: &str, text: &str) -> QuestionAskRes {
    decode(
        call(
            host,
            "question_ask",
            json!({"room_id": room_id, "actor_session": "root", "text": text, "meanwhile": "testing"}),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn render_ui_rejects_unknown_and_removed_slots() {
    let host = FakeHost::default();
    for slot in ["sidebar_top", "status_bar", "composer_top", "overlay"] {
        assert_eq!(
            call(&host, "render_ui", json!({ "slot": slot }))
                .unwrap_err()
                .code,
            "unknown_slot"
        );
    }
}

#[test]
fn details_panel_renders_empty_state() {
    let host = FakeHost::default();
    let tree = encode(&render_details(&host, "r1").unwrap()).unwrap();
    let heading = heading_items(&tree);
    assert_eq!(heading[0]["value"], "Requests");
    assert_eq!(heading[1]["value"], "0");
    assert_eq!(heading[1]["tone"], "muted");
    assert_eq!(heading.len(), 2);
    assert!(find(&tree, "value", "No pending requests").is_some());
}

#[test]
fn details_panel_renders_inline_cards_with_exact_op_ids_and_updates() {
    let host = FakeHost::default();
    let op = submit_owner_op(&host, "r1", "start helper");
    let asked = ask_root_question(&host, "r1", "ship it?");

    let tree = encode(&render_details(&host, "r1").unwrap()).unwrap();
    let heading = heading_items(&tree);
    assert_eq!(heading[1]["value"], "2");
    assert_eq!(heading[1]["tone"], "warning");
    assert_eq!(heading[2]["type"], "status_dot");
    assert_eq!(heading[2]["tone"], "warning");

    let approve = find(&tree, "id", &format!("dyna.ops.approve.{}", op.operation.id)).unwrap();
    assert_eq!(approve["payload"]["id"], op.operation.id);
    assert_eq!(approve["payload"]["decision"], "allow");
    let deny = find(&tree, "id", &format!("dyna.ops.deny.{}", op.operation.id)).unwrap();
    assert_eq!(deny["payload"]["id"], op.operation.id);
    assert_eq!(deny["payload"]["decision"], "deny");
    let answer = find(&tree, "id", &format!("dyna.ops.answer.{}", asked.question.id)).unwrap();
    assert_eq!(answer["payload"]["id"], asked.question.id);

    let _ = call(
        &host,
        "op_decide",
        json!({"id": op.operation.id, "decision": "deny"}),
    )
    .unwrap();
    assert_eq!(pending_count(&host, "r1"), json!("1"));
}

#[test]
fn inline_op_card_uses_code_node_preserving_whitespace() {
    let host = FakeHost::default();
    let exact_cmd = "mv \"a  b.txt\" \"c\td.txt\"\nprintf '  keep  spaces  '\n";
    call(
        &host,
        "op_submit",
        json!({
            "plugin_id": "dyna.machines",
            "kind": "hostexec.run",
            "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "summary": "fallback summary",
            "class": "owner",
            "execute_service": "service.machines",
            "card": {
                "title": "Run command on ovh-rise5",
                "body": "Inspect service status",
                "details": {
                    "machine": "ovh-rise5",
                    "cwd": "/srv/dynacho",
                    "command": exact_cmd
                }
            }
        }),
    )
    .unwrap();
    let panel = encode(&render_details(&host, "r1").unwrap()).unwrap();
    assert_eq!(
        find(&panel, "value", "Run command on ovh-rise5").unwrap()["bold"],
        json!(true)
    );
    assert_eq!(
        find(&panel, "value", "hostexec.run").unwrap()["mono"],
        json!(true)
    );
    assert!(find(&panel, "value", "Inspect service status").is_some());
    assert!(find(&panel, "value", "ovh-rise5").is_some());
    assert!(!panel.to_string().contains("\"command:\""));
    let cmd = find(&panel, "type", "code").unwrap();
    assert_eq!(cmd["value"], json!(exact_cmd));
}

#[test]
fn inline_op_card_renders_github_push_paths_and_deleted_as_code_blocks() {
    let host = FakeHost::default();
    call(
        &host,
        "op_submit",
        json!({
            "plugin_id": "dyna.rooms",
            "kind": "github.push",
            "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "summary": "Push to resident-labs/dynacho (main)",
            "class": "owner",
            "execute_service": "service.dyna_rooms",
            "card": {
                "title": "Push to resident-labs/dynacho (main)",
                "body": "2 file(s), 1 deletion(s), tree abc1234",
                "details": {
                    "repo": "resident-labs/dynacho",
                    "branch": "main",
                    "create_branch": false,
                    "paths": ["src/a.rs", "deleted: notes.txt"],
                    "deleted": ["src/old.rs"]
                }
            }
        }),
    )
    .unwrap();
    let panel = encode(&render_details(&host, "r1").unwrap()).unwrap();
    for expected in [
        "Repo:",
        "resident-labs/dynacho",
        "Branch:",
        "Create branch:",
        "No",
        "Paths:",
        "Deleted:",
        "src/a.rs\ndeleted: notes.txt",
        "src/old.rs",
    ] {
        assert!(find(&panel, "value", expected).is_some(), "missing {expected}");
    }
    assert!(!panel.to_string().contains('\u{200B}'));
}

#[test]
fn inline_op_card_renders_scalar_detail_with_repeated_spaces_as_verbatim_code() {
    let host = FakeHost::default();
    let spaced_cwd = "/srv/my  spaced  dir";
    call(
        &host,
        "op_submit",
        json!({
            "plugin_id": "dyna.machine-tools",
            "kind": "machine.exec.mch_1",
            "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "summary": "Run command on ovh-rise5",
            "class": "owner",
            "execute_service": "service.dyna_machine_tools",
            "card": {
                "title": "Run command on ovh-rise5",
                "body": "",
                "details": {
                    "target": "pip@100.64.0.10:22",
                    "cwd": spaced_cwd,
                    "command": "pwd"
                }
            }
        }),
    )
    .unwrap();
    let panel = encode(&render_details(&host, "r1").unwrap()).unwrap();
    let cwd_node = find(&panel, "value", spaced_cwd).unwrap();
    assert_eq!(cwd_node["type"], json!("code"));
}

#[test]
fn render_details_scopes_strictly_to_requested_room_without_selection_events() {
    let host = FakeHost::default();
    let op_a = submit_owner_op(&host, "r1", "room-a-op");
    let op_b = submit_owner_op(&host, "r2", "room-b-op");

    let r1 = encode(&render_details(&host, "r1").unwrap()).unwrap();
    assert!(r1.to_string().contains("room-a-op"));
    assert!(!r1.to_string().contains("room-b-op"));
    assert_eq!(
        find(&r1, "id", &format!("dyna.ops.approve.{}", op_a.operation.id)).unwrap()["payload"]["id"],
        op_a.operation.id
    );

    let r2 = encode(&render_details(&host, "r2").unwrap()).unwrap();
    assert!(r2.to_string().contains("room-b-op"));
    assert!(!r2.to_string().contains("room-a-op"));
    assert_eq!(
        find(&r2, "id", &format!("dyna.ops.approve.{}", op_b.operation.id)).unwrap()["payload"]["id"],
        op_b.operation.id
    );
    assert_eq!(
        find(&r2, "id", &format!("dyna.ops.deny.{}", op_b.operation.id)).unwrap()["payload"]["id"],
        op_b.operation.id
    );
}

#[test]
fn inline_cards_show_session_names_not_ids() {
    let host = FakeHost::default();
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "worker", "name": "rooms-implementer", "parent": null, "state": "open"}}),
    ];
    let _ = submit_owner_op(&host, "r1", "start helper");
    call(
        &host,
        "question_ask",
        json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"}),
    )
    .unwrap();
    let panel_json = serde_json::to_string(&render_details(&host, "r1").unwrap()).unwrap();
    assert_eq!(panel_json.matches("rooms-implementer").count(), 2);
    assert!(!panel_json.contains("\"label\":\"worker\""));
}

#[test]
fn render_details_filters_to_owner_decided_ops() {
    let host = FakeHost::default();
    let delegated: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "class": "delegated",
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(pending_count(&host, "r1"), json!("0"));

    call(
        &host,
        "op_decide",
        json!({"id": delegated.operation.id, "decision": "forward", "actor_session": "root"}),
    )
    .unwrap();
    assert_eq!(pending_count(&host, "r1"), json!("1"));
}

#[test]
fn ui_action_rejects_unknown_and_removed_modal_actions() {
    let host = FakeHost::default();
    for action in ["nope", "ops.open_requests_modal", "ops.close_requests_modal"] {
        let res = ui_action(&host, action, json!({})).unwrap();
        assert!(!res.ok);
        assert!(res.message.unwrap().contains("unknown action"));
    }
}

#[test]
fn ui_action_decides_drops_actor_session_and_answers_from_fields() {
    let host = FakeHost::default();
    let submitted = submit_owner_op(&host, "r1", "start helper");
    let denied = ui_action(
        &host,
        "ops.decide",
        json!({"id": submitted.operation.id, "decision": "deny", "actor_session": "worker"}),
    )
    .unwrap();
    assert!(denied.ok, "{:?}", denied.message);

    let asked = ask_root_question(&host, "r1", "ship it?");
    let id = asked.question.id;
    let field = format!("dyna_q_answer_{id}");
    let answered = ui_action(
        &host,
        "ops.question_answer",
        json!({"id": id, "answer_field": field, "fields": {field.clone(): "ship it"}}),
    )
    .unwrap();
    assert!(answered.ok, "{:?}", answered.message);
}
