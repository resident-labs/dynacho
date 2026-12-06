use super::*;

fn render(host: &FakeHost, slot: &str) -> Result<nacho_contracts::ui::UiSurface, HostError> {
    call(host, "render_ui", json!({ "slot": slot })).and_then(decode)
}

fn ui_action(
    host: &FakeHost,
    action: &str,
    payload: Value,
) -> Result<nacho_contracts::ui::UiActionRes, HostError> {
    let req = json!({
        "surface_id": "dyna.ops.requests-modal",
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

fn pending_row_count(host: &FakeHost) -> Value {
    let surface = render(host, "dyna_rooms_details_panel").unwrap();
    let tree = encode(&surface).unwrap();
    let row = find(&tree, "id", "dyna.ops.requests.pending").unwrap();
    row["children"][0]["children"][2]["value"].clone()
}

#[test]
fn render_ui_rejects_unknown_and_removed_slots() {
    let host = FakeHost::default();
    for slot in ["sidebar_top", "status_bar", "composer_top"] {
        assert_eq!(render(&host, slot).unwrap_err().code, "unknown_slot");
    }
}

fn assert_overlay_empty(host: &FakeHost) {
    let closed = render(host, "overlay").unwrap();
    assert_eq!(closed.id, "dyna.ops.requests-modal");
    assert!(matches!(
        closed.root,
        nacho_contracts::ui::UiNode::Box { ref children, .. } if children.is_empty()
    ));
}

fn submit_owner_op(host: &FakeHost) -> OpSubmitRes {
    decode(
        call(
            host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "summary": "start helper",
                "class": "owner",
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap()
}

fn ask_root_question(host: &FakeHost) -> QuestionAskRes {
    decode(
        call(
            host,
            "question_ask",
            json!({"room_id": "r1", "actor_session": "root", "text": "ship it?", "meanwhile": "testing"}),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn details_row_renders_empty_state() {
    let host = FakeHost::default();
    let row_surface = render(&host, "dyna_rooms_details_panel").unwrap();
    assert_eq!(row_surface.id, "dyna.ops.requests-row");
    let row_tree = encode(&row_surface).unwrap();
    assert!(find(&row_tree, "value", "Requests").is_some());
    let clickable = find(&row_tree, "id", "dyna.ops.requests.pending").unwrap();
    assert_eq!(clickable["action_id"], "ops.open_requests_modal");
    let left = clickable["children"][0]["children"].as_array().unwrap();
    assert_eq!(left[0]["name"], "shield-check");
    assert_eq!(left[0]["tone"], "muted");
    assert_eq!(left[1]["value"], "Pending");
    assert_eq!(left[2]["value"], "0");
    assert_eq!(left[2]["tone"], "muted");
    assert_eq!(left.len(), 3);
}

#[test]
fn modal_handles_empty_open_and_close_states() {
    let host = FakeHost::default();
    assert_overlay_empty(&host);

    let opened = ui_action(&host, "ops.open_requests_modal", Value::Null).unwrap();
    assert!(opened.ok, "{:?}", opened.message);
    assert_eq!(
        host.kv
            .lock()
            .unwrap()
            .get(&("dyna_ops".to_owned(), "ui_requests_modal".to_owned())),
        Some(&json!(true))
    );
    let modal = encode(&render(&host, "overlay").unwrap()).unwrap();
    assert_eq!(modal["root"]["type"], "overlay");
    assert_eq!(modal["root"]["id"], "dyna.ops.requests-modal");
    assert_eq!(modal["root"]["dim_backdrop"], json!(true));
    assert_eq!(
        modal["root"]["dismiss"]["action_id"],
        "ops.close_requests_modal"
    );
    assert!(find(&modal, "value", "No pending requests").is_some());
    assert!(find(&modal, "id", "dyna.ops.requests-modal.close").is_some());

    let close_res = ui_action(&host, "ops.close_requests_modal", Value::Null).unwrap();
    assert!(close_res.ok, "{:?}", close_res.message);
    assert_overlay_empty(&host);
}

#[test]
fn details_row_shows_warning_badge_and_updates_after_decision() {
    let host = FakeHost::default();
    host.select_room(Some("r1"));
    let op = submit_owner_op(&host);
    let _asked = ask_root_question(&host);

    let row_tree = encode(&render(&host, "dyna_rooms_details_panel").unwrap()).unwrap();
    let clickable = find(&row_tree, "id", "dyna.ops.requests.pending").unwrap();
    let left = clickable["children"][0]["children"].as_array().unwrap();
    assert_eq!(left[0]["tone"], "warning");
    assert_eq!(left[2]["value"], "2");
    assert_eq!(left[2]["tone"], "warning");
    assert_eq!(left[3]["type"], "status_dot");
    assert_eq!(left[3]["tone"], "warning");

    let _ = call(
        &host,
        "op_decide",
        json!({"id": op.operation.id, "decision": "deny"}),
    )
    .unwrap();
    assert_eq!(pending_row_count(&host), json!("1"));
}

#[test]
fn render_ui_lists_pending_ops_and_questions_and_updates_emit() {
    let host = FakeHost::default();
    host.select_room(Some("r1"));
    let op = submit_owner_op(&host);
    let asked = ask_root_question(&host);

    let _ = ui_action(&host, "ops.open_requests_modal", Value::Null).unwrap();
    let modal = render(&host, "overlay").unwrap();
    let modal_json = serde_json::to_string(&modal).unwrap();
    for expected in [
        "Requests",
        "start helper",
        "ship it?",
        "ops.decide",
        "ops.question_answer",
        "service.dyna_ops",
        op.operation.id.as_str(),
        asked.question.id.as_str(),
    ] {
        assert!(modal_json.contains(expected), "missing {expected}");
    }
    assert!(!modal_json.contains("service.dyna_ui"));

    let events = host.events.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let updates = events
        .iter()
        .filter(|(t, _)| t == nacho_contracts::topics::UI_UPDATED)
        .count();
    assert!(updates >= 3);
}

#[test]
fn modal_renders_op_card_title_body_details_and_command_box() {
    let host = FakeHost::default();
    host.select_room(Some("r1"));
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
                    "command": "systemctl status dyna"
                }
            }
        }),
    )
    .unwrap();
    let _ = ui_action(&host, "ops.open_requests_modal", Value::Null).unwrap();
    let modal = encode(&render(&host, "overlay").unwrap()).unwrap();
    let text = modal.to_string();
    assert_eq!(
        find(&modal, "value", "Run command on ovh-rise5").unwrap()["bold"],
        json!(true)
    );
    assert_eq!(
        find(&modal, "value", "hostexec.run").unwrap()["mono"],
        json!(true)
    );
    assert!(find(&modal, "value", "Inspect service status").is_some());
    assert!(find(&modal, "value", "machine:").is_some());
    assert!(find(&modal, "value", "ovh-rise5").is_some());
    assert!(find(&modal, "value", "cwd:").is_some());
    assert!(find(&modal, "value", "/srv/dynacho").is_some());
    assert!(!text.contains("\"command:\""));
    let cmd = find(&modal, "value", "systemctl status dyna").unwrap();
    assert_eq!(cmd["mono"], json!(true));
    let code_bg = serde_json::to_string(&nacho_contracts::ui::SurfaceBg::Code).unwrap();
    assert!(text.contains(&format!("\"bg\":{code_bg}")));
}

#[test]
fn modal_shows_session_names_not_ids() {
    let host = FakeHost::default();
    host.select_room(Some("r1"));
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "worker", "name": "rooms-implementer", "parent": null, "state": "open"}}),
    ];
    call(
        &host,
        "op_submit",
        json!({
            "plugin_id": "dyna.rooms",
            "kind": "session.start",
            "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "summary": "start helper",
            "class": "owner",
            "execute_service": "service.dyna_rooms"
        }),
    )
    .unwrap();
    call(
        &host,
        "question_ask",
        json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"}),
    )
    .unwrap();
    let _ = ui_action(&host, "ops.open_requests_modal", Value::Null).unwrap();
    let modal = render(&host, "overlay").unwrap();
    let modal_json = serde_json::to_string(&modal).unwrap();
    assert_eq!(modal_json.matches("rooms-implementer").count(), 2);
    assert!(!modal_json.contains("\"label\":\"worker\""));
}

#[test]
fn render_ui_filters_to_owner_decided_and_selected_room() {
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
    assert_eq!(pending_row_count(&host), json!("0"));

    host.select_room(Some("r1"));
    assert_eq!(pending_row_count(&host), json!("0"));

    call(
        &host,
        "op_decide",
        json!({"id": delegated.operation.id, "decision": "forward", "actor_session": "root"}),
    )
    .unwrap();
    assert_eq!(pending_row_count(&host), json!("1"));
}

#[test]
fn ui_action_rejects_unknown_actions() {
    let host = FakeHost::default();
    let unknown = ui_action(&host, "nope", json!({})).unwrap();
    assert!(!unknown.ok);
    assert!(unknown.message.unwrap().contains("unknown action"));
}

#[test]
fn ui_action_decides_drops_actor_session_and_answers_from_fields() {
    let host = FakeHost::default();
    host.select_room(Some("r1"));
    let submitted: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "summary": "start helper",
                "class": "owner",
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let op = submitted.operation.id;
    let denied = ui_action(
        &host,
        "ops.decide",
        json!({"id": op, "decision": "deny", "actor_session": "worker"}),
    )
    .unwrap();
    assert!(denied.ok, "{:?}", denied.message);

    let asked: QuestionAskRes = decode(
        call(
            &host,
            "question_ask",
            json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"}),
        )
        .unwrap(),
    )
    .unwrap();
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
