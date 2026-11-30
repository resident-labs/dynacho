use super::*;

fn render(host: &FakeHost, caller: Option<&str>, slot: &str) -> Result<nacho_contracts::ui::UiSurface, HostError> {
    call(host, caller, "render_ui", json!({ "slot": { "kind": "named", "name": slot } }))
        .and_then(decode)
}

#[test]
fn render_ui_gates_caller_and_rejects_unknown_slot() {
    let host = FakeHost::default();
    for bad in [None, Some("nacho.ui.registry"), Some("dyna.owner"), Some("dyna.ui"), Some("evil")] {
        assert_eq!(render(&host, bad, "status_bar").unwrap_err().code, "forbidden", "caller {bad:?}");
    }
    assert_eq!(
        render(&host, Some("nacho.ui-registry"), "sidebar_top").unwrap_err().code,
        "unknown_slot"
    );
}

#[test]
fn render_ui_is_empty_and_muted_when_nothing_pending() {
    let host = FakeHost::default();
    let pill = render(&host, Some("nacho.ui-registry"), "status_bar").unwrap();
    let json = serde_json::to_string(&pill).unwrap();
    assert!(json.contains("No pending approvals"));
    assert_eq!(pill.id, "dyna.ops.status-pill");
    let banner = render(&host, Some("nacho.ui-registry"), "composer_top").unwrap();
    assert!(matches!(
        banner.root,
        nacho_contracts::ui::UiNode::Box { ref children, .. } if children.is_empty()
    ));
}

#[test]
fn render_ui_lists_pending_ops_and_questions_and_updates_emit() {
    let host = FakeHost::default();
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some("r1".to_owned());
    let op: OpSubmitRes = decode(
        call(&host, Some("dyna.rooms"), "op_submit", json!({
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "summary": "start helper",
            "class": "owner", "execute_service": "service.dyna_rooms"
        }))
        .unwrap(),
    )
    .unwrap();
    let _ = call(&host, Some("dyna.owner"), "grant_ask_owner", json!({"room_id": "r1", "session_id": "worker"})).unwrap();
    let asked: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"}))
            .unwrap(),
    )
    .unwrap();

    let pill = render(&host, Some("nacho.ui-registry"), "status_bar").unwrap();
    let pill_json = serde_json::to_string(&pill).unwrap();
    assert!(pill_json.contains("Needs you: 2 pending (1 approval, 1 question)"));

    let banner = render(&host, Some("nacho.ui-registry"), "composer_top").unwrap();
    let banner_json = serde_json::to_string(&banner).unwrap();
    assert!(banner_json.contains("Needs you"));
    assert!(banner_json.contains("start helper"));
    assert!(banner_json.contains("ship it?"));
    assert!(banner_json.contains("ops.decide"));
    assert!(banner_json.contains("ops.question_answer"));
    assert!(banner_json.contains("service.dyna_ops"));
    assert!(!banner_json.contains("service.dyna_ui"));
    assert!(banner_json.contains(&op.operation.id));
    assert!(banner_json.contains(&asked.question.id));

    let events = host.events.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let updates = events.iter().filter(|(t, _)| t == nacho_contracts::topics::UI_UPDATED).count();
    assert!(updates >= 2);

    let _ = call(&host, Some("dyna.ui"), "op_decide", json!({"id": op.operation.id, "approve": false})).unwrap();
    let after = render(&host, Some("nacho.ui-registry"), "status_bar").unwrap();
    assert!(serde_json::to_string(&after).unwrap().contains("Needs you: 1 pending (0 approvals, 1 question)"));
}

#[test]
fn composer_banner_shows_session_names_not_ids() {
    let host = FakeHost::default();
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some("r1".to_owned());
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "worker", "name": "rooms-implementer", "parent": "lead", "state": "open"}}),
    ];
    call(&host, Some("dyna.rooms"), "op_submit", json!({
        "kind": "session.start", "room_id": "r1",
        "actor": {"kind": "session", "session": "worker"},
        "summary": "start helper",
        "class": "owner", "execute_service": "service.dyna_rooms"
    }))
    .unwrap();
    call(&host, Some("dyna.owner"), "grant_ask_owner", json!({"room_id": "r1", "session_id": "worker"})).unwrap();
    call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"})).unwrap();
    let banner = render(&host, Some("nacho.ui-registry"), "composer_top").unwrap();
    let banner_json = serde_json::to_string(&banner).unwrap();
    assert_eq!(banner_json.matches("rooms-implementer").count(), 2);
    assert!(!banner_json.contains("\"label\":\"worker\""));
}

#[test]
fn render_ui_without_selection_shows_only_roomless_pending() {
    let host = FakeHost::default();
    call(&host, Some("dyna.rooms"), "op_submit", json!({
        "kind": "session.start", "room_id": "r1",
        "actor": {"kind": "session", "session": "worker"},
        "class": "owner", "execute_service": "service.dyna_rooms"
    }))
    .unwrap();
    let pill = render(&host, Some("nacho.ui-registry"), "status_bar").unwrap();
    assert!(serde_json::to_string(&pill).unwrap().contains("No pending approvals"));
}

fn ui_action(host: &FakeHost, caller: Option<&str>, action: &str, payload: Value) -> Result<nacho_contracts::ui::UiActionRes, HostError> {
    let req = json!({
        "surface_id": "dyna.ops.composer-banner",
        "plugin_id": "dyna.ops",
        "service": "service.dyna_ops",
        "action_id": action,
        "payload": payload,
    });
    call(host, caller, "ui_action", req).and_then(decode)
}

#[test]
fn ui_action_is_open_to_the_registry_only_and_rejects_unknown_actions() {
    let host = FakeHost::default();
    for bad in [None, Some("dyna.ui"), Some("dyna.owner"), Some("evil")] {
        assert_eq!(ui_action(&host, bad, "ops.decide", json!({})).unwrap_err().code, "forbidden", "caller {bad:?}");
    }
    let unknown = ui_action(&host, Some("nacho.ui-registry"), "nope", json!({})).unwrap();
    assert!(!unknown.ok);
    assert!(unknown.message.unwrap().contains("unknown action"));
}

#[test]
fn ui_action_decides_drops_actor_session_and_answers_from_fields() {
    let host = FakeHost::default();
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some("r1".to_owned());
    let submitted: OpSubmitRes = decode(
        call(&host, Some("dyna.rooms"), "op_submit", json!({
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "summary": "start helper",
            "class": "owner", "execute_service": "service.dyna_rooms"
        }))
        .unwrap(),
    )
    .unwrap();
    let op = submitted.operation.id;
    let denied = ui_action(
        &host,
        Some("nacho.ui-registry"),
        "ops.decide",
        json!({"id": op, "approve": false, "actor_session": "worker"}),
    )
    .unwrap();
    assert!(denied.ok, "{:?}", denied.message);

    call(&host, Some("dyna.owner"), "grant_ask_owner", json!({"room_id": "r1", "session_id": "worker"})).unwrap();
    let asked: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"})).unwrap(),
    )
    .unwrap();
    let id = asked.question.id;
    let field = format!("dyna_q_answer_{id}");
    let answered = ui_action(
        &host,
        Some("nacho.ui-registry"),
        "ops.question_answer",
        json!({"id": id, "answer_field": field, "fields": {field.clone(): "ship it"}}),
    )
    .unwrap();
    assert!(answered.ok, "{:?}", answered.message);
}
