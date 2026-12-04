use super::*;

pub(super) fn submit(host: &FakeHost, session: &str, kind: &str) -> Operation {
    let res: OpSubmitRes = decode(
        call(
            host,
            "op_submit",
            json!({
                "plugin_id": "dyna.github", "kind": kind, "room_id": "r1",
                "actor": {"kind": "session", "session": session},
                "summary": format!("do {kind}"),
                "class": "delegated", "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    res.operation
}

fn decide(host: &FakeHost, id: &str, session: &str, decision: &str) -> Result<Value, HostError> {
    call(
        host,
        "op_decide",
        json!({"id": id, "decision": decision, "actor_session": session}),
    )
}

pub(super) fn grant_lead(host: &FakeHost, kind: &str) {
    call(
        host,
        "link_op",
        json!({
            "session_id": "root", "room_id": "r1",
            "payload": {"action": "grant", "session": "lead", "kinds": [kind]}
        }),
    )
    .unwrap();
}

pub(super) fn notices_to(host: &FakeHost, target: Option<&str>) -> Vec<String> {
    host.notices
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|n| n["session_id"].as_str().filter(|s| !s.is_empty()) == target)
        .map(|n| n["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

pub(super) fn get(host: &FakeHost, id: &str) -> Operation {
    let res: OpGetRes = decode(call(host, "op_get", json!({"id": id})).unwrap()).unwrap();
    res.operation
}

#[test]
fn request_goes_to_root_without_grants_and_lead_with_one() {
    let host = FakeHost::default();
    let op = submit(&host, "worker", "github.edit");
    assert_eq!(get(&host, &op.id).decider, Some(Principal::session("root")));
    assert_eq!(notices_to(&host, Some("root")).len(), 1);
    grant_lead(&host, "github.*");
    let op2 = submit(&host, "worker", "github.merge");
    assert_eq!(
        get(&host, &op2.id).decider,
        Some(Principal::session("lead"))
    );
    assert!(notices_to(&host, Some("lead"))[0].contains("worker asks"));
}

#[test]
fn closed_decider_is_skipped_and_notice_is_sent_only_where_it_changed() {
    let host = FakeHost::default();
    grant_lead(&host, "github.edit");
    let kept = submit(&host, "worker", "github.edit");
    let other = submit(&host, "worker", "github.other");
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "root", "parent": null, "state": "open"}}),
        json!({"session": {"id": "lead", "parent": "root", "state": "closed"}}),
        json!({"session": {"id": "worker", "parent": "lead", "state": "open"}}),
        json!({"session": {"id": "sibling", "parent": "lead", "state": "open"}}),
    ];
    let before = notices_to(&host, Some("root")).len();
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({"room_id": "r1", "closed": ["lead"]}),
    ));
    assert_eq!(
        get(&host, &kept.id).decider,
        Some(Principal::session("root"))
    );
    assert_eq!(
        get(&host, &other.id).decider,
        Some(Principal::session("root"))
    );
    assert_eq!(notices_to(&host, Some("root")).len(), before + 1);
}

#[test]
fn requester_and_owner_cannot_forward_a_request_waiting_on_the_lead() {
    let host = named_host();
    grant_lead(&host, "github.edit");
    let op = submit(&host, "worker", "github.edit");
    assert_eq!(
        decide(&host, &op.id, "worker", "forward").unwrap_err().code,
        "forbidden"
    );
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({"id": op.id, "decision": "forward"})
        )
        .unwrap_err()
        .code,
        "forbidden"
    );
    assert!(get(&host, &op.id).chain.is_empty());
    assert!(host.activity.lock().unwrap().is_empty());
}

#[test]
fn forward_climbs_and_owner_forward_is_posted_to_the_feed_once() {
    let host = named_host();
    grant_lead(&host, "github.edit");
    let op = submit(&host, "worker", "github.edit");
    decide(&host, &op.id, "lead", "forward").unwrap();
    let root_notices = notices_to(&host, Some("root"));
    assert_eq!(root_notices.len(), 1);
    assert!(root_notices[0].ends_with("forwarded by Lead One"));
    let after = get(&host, &op.id);
    assert_eq!(after.decider, Some(Principal::session("root")));
    assert_eq!(after.chain.len(), 1);
    assert_eq!(
        decide(&host, &op.id, "lead", "allow").unwrap_err().code,
        "forbidden"
    );
    decide(&host, &op.id, "root", "forward").unwrap();
    let feed = notices_to(&host, None);
    assert_eq!(feed.len(), 1);
    assert!(feed[0].ends_with("forwarded by Boss; it waits for the owner"));
    assert!(notices_to(&host, Some("worker")).is_empty());
    assert_eq!(get(&host, &op.id).decider, Some(Principal::Owner));
    assert_eq!(
        decide(&host, &op.id, "root", "forward").unwrap_err().code,
        "forbidden"
    );
    let done: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({"id": op.id, "decision": "allow"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(done.operation.state, OpState::Done);
    let requester_notices = notices_to(&host, Some("worker"));
    assert_eq!(requester_notices.len(), 1);
    assert!(requester_notices[0].contains("allowed by the owner and completed"));
    assert_eq!(
        *host.activity.lock().unwrap(),
        [
            json!({"session_id": "worker", "kind": "activity", "payload": {"text": "Lead One forwarded your request"}}),
            json!({"session_id": "worker", "kind": "activity", "payload": {"text": "Boss forwarded your request"}}),
        ]
    );
}

#[test]
fn forward_with_a_failed_commit_publishes_nothing() {
    let host = named_host();
    grant_lead(&host, "github.edit");
    let op = submit(&host, "worker", "github.edit");
    let before = host.notices.lock().unwrap().len();
    host.fail_op_write.store(true, Ordering::SeqCst);
    let error = decide(&host, &op.id, "lead", "forward").unwrap_err();
    assert_eq!(error.code, "storage_error");
    assert!(get(&host, &op.id).chain.is_empty());
    assert_eq!(host.notices.lock().unwrap().len(), before);
    assert!(host.activity.lock().unwrap().is_empty());
}

#[test]
fn deny_notifies_requester_with_decider_and_chain() {
    let host = FakeHost::default();
    grant_lead(&host, "github.edit");
    let op = submit(&host, "worker", "github.edit");
    decide(&host, &op.id, "lead", "forward").unwrap();
    assert!(host.activity.lock().unwrap().is_empty());
    decide(&host, &op.id, "root", "deny").unwrap();
    let text = notices_to(&host, Some("worker")).pop().unwrap();
    assert!(text.contains("denied by root") && text.contains("Forwarded by lead"));
}

#[test]
fn authority_holder_runs_at_once_and_other_kinds_climb() {
    let host = FakeHost::default();
    call(
        &host,
        "link_op",
        json!({
            "session_id": "root", "room_id": "r1",
            "payload": {"action": "grant", "session": "worker", "kinds": ["github.edit"]}
        }),
    )
    .unwrap();
    assert_eq!(submit(&host, "worker", "github.edit").state, OpState::Done);
    assert_eq!(
        submit(&host, "worker", "github.edit.foreign").state,
        OpState::Pending
    );
    assert_eq!(submit(&host, "root", "anything").state, OpState::Done);
}

#[test]
fn requester_close_withdraws_and_expiry_is_announced() {
    let host = FakeHost::default();
    let op = submit(&host, "worker", "github.edit");
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({"room_id": "r1", "closed": ["worker"]}),
    ));
    assert_eq!(get(&host, &op.id).state, OpState::Withdrawn);
    let pending = submit(&host, "sibling", "github.edit");
    host.set_now(host.now_ms() + crate::models::DEFAULT_EXPIRES_IN_MS + 1);
    let _ = call(&host, "op_expire", json!({}));
    assert_eq!(get(&host, &pending.id).state, OpState::Expired);
    assert!(
        notices_to(&host, Some("sibling"))
            .iter()
            .any(|t| t.contains("expired"))
    );
}

#[test]
fn can_decide_for_decider_root_owner_and_stranger() {
    let host = named_host();
    grant_lead(&host, "github.edit");
    let op = submit(&host, "worker", "github.edit");
    assert_eq!(
        decide(&host, &op.id, "sibling", "allow").unwrap_err().code,
        "forbidden"
    );
    assert!(decide(&host, &op.id, "root", "deny").is_ok());
    let op2 = submit(&host, "worker", "github.edit");
    assert!(decide(&host, &op2.id, "lead", "allow").is_ok());
    let op3 = submit(&host, "worker", "github.edit");
    assert!(
        call(
            &host,
            "op_decide",
            json!({"id": op3.id, "decision": "deny"})
        )
        .is_ok()
    );
    assert!(host.activity.lock().unwrap().is_empty());
}

#[test]
fn a_second_unrelated_close_posts_nothing() {
    let host = FakeHost::default();
    grant_lead(&host, "github.edit");
    submit(&host, "worker", "github.edit");
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "root", "parent": null, "state": "open"}}),
        json!({"session": {"id": "lead", "parent": "root", "state": "closed"}}),
        json!({"session": {"id": "worker", "parent": "lead", "state": "open"}}),
        json!({"session": {"id": "sibling", "parent": "lead", "state": "closed"}}),
    ];
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({"room_id": "r1", "closed": ["lead"]}),
    ));
    let after_first = notices_to(&host, Some("root")).len();
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({"room_id": "r1", "closed": ["sibling"]}),
    ));
    assert_eq!(notices_to(&host, Some("root")).len(), after_first);
}

#[test]
fn expired_pending_op_is_not_changed_by_decide_or_withdraw() {
    let host = FakeHost::default();
    let op = submit(&host, "worker", "github.edit");
    host.set_now(host.now_ms() + crate::models::DEFAULT_EXPIRES_IN_MS + 1);
    assert_eq!(
        decide(&host, &op.id, "root", "allow").unwrap_err().code,
        "conflict"
    );
    let withdraw = call(
        &host,
        "op_withdraw",
        json!({"id": op.id, "actor_session": "worker"}),
    );
    assert_eq!(withdraw.unwrap_err().code, "conflict");
    assert_eq!(get(&host, &op.id).state, OpState::Pending);
}

pub(super) fn named_host() -> FakeHost {
    let host = FakeHost::default();
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "root", "parent": null, "state": "open", "name": "Boss"}}),
        json!({"session": {"id": "lead", "parent": "root", "state": "open", "name": "Lead One"}}),
        json!({"session": {"id": "worker", "parent": "lead", "state": "open", "name": "Builder"}}),
        json!({"session": {"id": "sibling", "parent": "lead", "state": "open"}}),
    ];
    host
}

#[test]
fn notices_use_session_names() {
    let host = named_host();
    let op = submit(&host, "worker", "github.edit");
    assert!(notices_to(&host, Some("root"))[0].starts_with("Builder asks"));
    decide(&host, &op.id, "root", "deny").unwrap();
    assert!(
        notices_to(&host, Some("worker"))
            .pop()
            .unwrap()
            .contains("denied by Boss")
    );
}
