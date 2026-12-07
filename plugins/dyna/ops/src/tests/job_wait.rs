#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use nacho_contracts::tools::PreInvokePayload;
use serde_json::{Value, json};

use super::*;
use crate::manifest::TOPIC_OPS_CLASSIFY;
use crate::models::{ClassifyDecision, ClassifyGateSpec, ClassifyPayload, OpClass};
use crate::pre_invoke::handle_pre_invoke;

fn set_push_classifier(host: &FakeHost, summary: &str) {
    let summary = summary.to_owned();
    host.set_classifier(Box::new(move |topic, data| {
        assert_eq!(topic, TOPIC_OPS_CLASSIFY);
        let mut payload: ClassifyPayload = decode(data)?;
        payload.decision = Some(ClassifyDecision::Gate(ClassifyGateSpec {
            kind: "github.push".to_owned(),
            class: OpClass::Delegated,
            summary: summary.clone(),
            card: None,
            snapshot: None,
        }));
        encode(&payload)
    }));
}

fn request_push_op(host: &FakeHost, branch: &str) -> String {
    let res = block_on(handle_pre_invoke(
        host,
        &Gate::default(),
        PreInvokePayload {
            session_id: "worker".to_owned(),
            tool_name: "push".to_owned(),
            arguments: json!({ "branch": branch }),
            result: None,
        },
    ))
    .unwrap()
    .unwrap();
    let parsed: Value = serde_json::from_str(&res.result.unwrap().output).unwrap();
    parsed["op_id"].as_str().unwrap().to_owned()
}

#[test]
fn pending_op_emits_job_wait_before_decider_notice_and_dedup_does_not_repeat() {
    let host = FakeHost::default();
    set_push_classifier(&host, "push feat");

    let op_id = request_push_op(&host, "feat");
    let waits = host.job_waits.lock().unwrap().clone();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].1, 0);
    assert_eq!(waits[0].0["session_id"], "worker");
    assert_eq!(waits[0].0["id"], op_id);
    assert_eq!(waits[0].0["label"], "push feat");
    assert_eq!(waits[0].0["transition"], "background");

    let decider_notice = host
        .notices
        .lock()
        .unwrap()
        .iter()
        .find(|n| n["session_id"] == "root")
        .cloned()
        .unwrap();
    assert!(decider_notice.get("job_completion").is_none());

    let dup_id = request_push_op(&host, "feat");
    assert_eq!(dup_id, op_id);
    assert_eq!(host.job_waits.lock().unwrap().len(), 1);
}

#[test]
fn op_outcomes_emit_job_completion_finished_and_cancelled() {
    let host = FakeHost::default();
    set_push_classifier(&host, "");

    let op_approve = request_push_op(&host, "b-approve");
    assert_eq!(host.job_waits.lock().unwrap()[0].0["label"], "github.push");
    host.notices.lock().unwrap().clear();
    let _: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({ "id": &op_approve, "decision": "allow", "actor_session": "root" }),
        )
        .unwrap(),
    )
    .unwrap();
    let approved_notice = host.notices.lock().unwrap()[0].clone();
    assert_eq!(approved_notice["job_completion"]["id"], op_approve);
    assert_eq!(approved_notice["job_completion"]["status"], "finished");

    let op_deny = request_push_op(&host, "b-deny");
    host.notices.lock().unwrap().clear();
    let _: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({ "id": &op_deny, "decision": "deny", "actor_session": "root" }),
        )
        .unwrap(),
    )
    .unwrap();
    let denied_notice = host.notices.lock().unwrap()[0].clone();
    assert_eq!(denied_notice["job_completion"]["id"], op_deny);
    assert_eq!(denied_notice["job_completion"]["status"], "cancelled");

    let op_withdraw = request_push_op(&host, "b-withdraw");
    host.notices.lock().unwrap().clear();
    let _: OpWithdrawRes = decode(
        call(&host, "op_withdraw", json!({ "id": &op_withdraw })).unwrap(),
    )
    .unwrap();
    let withdrawn_notice = host.notices.lock().unwrap()[0].clone();
    assert_eq!(withdrawn_notice["job_completion"]["id"], op_withdraw);
    assert_eq!(withdrawn_notice["job_completion"]["status"], "cancelled");

    let op_expire = request_push_op(&host, "b-expire");
    host.notices.lock().unwrap().clear();
    host.set_now(10_000_000_000);
    let _: OpExpireRes = decode(call(&host, "op_expire", json!({})).unwrap()).unwrap();
    let expired_notice = host
        .notices
        .lock()
        .unwrap()
        .iter()
        .find(|n| n["job_completion"]["id"] == op_expire)
        .cloned()
        .unwrap();
    assert_eq!(expired_notice["job_completion"]["status"], "cancelled");
}

#[test]
fn self_withdraw_releases_job_hold_directly() {
    let host = FakeHost::default();
    set_push_classifier(&host, "push self");

    let op_id = request_push_op(&host, "self-branch");
    host.notices.lock().unwrap().clear();
    let _: OpWithdrawRes = decode(
        call(
            &host,
            "op_withdraw",
            json!({ "id": &op_id, "actor_session": "worker" }),
        )
        .unwrap(),
    )
    .unwrap();

    assert!(host.notices.lock().unwrap().is_empty());
    let releases = host.releases.lock().unwrap().clone();
    assert!(releases.iter().any(|r| {
        r["session_id"] == "worker" && r["kind"] == "job" && r["id"] == op_id
    }));
}

#[test]
fn target_session_close_notifies_open_requester_with_cancelled_job_completion() {
    let host = FakeHost::default();
    set_push_classifier(&host, "close sibling");

    let res = block_on(handle_pre_invoke(
        &host,
        &Gate::default(),
        PreInvokePayload {
            session_id: "worker".to_owned(),
            tool_name: "session".to_owned(),
            arguments: json!({ "action": "close", "session": "sibling" }),
            result: None,
        },
    ))
    .unwrap()
    .unwrap();
    let op_id = serde_json::from_str::<Value>(&res.result.unwrap().output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();

    host.notices.lock().unwrap().clear();
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({ "room_id": "r1", "closed": ["sibling"] }),
    ));

    let notices = host.notices.lock().unwrap().clone();
    let cancelled = notices
        .iter()
        .find(|n| n["session_id"] == "worker" && n["job_completion"]["id"] == op_id)
        .unwrap();
    assert_eq!(cancelled["job_completion"]["status"], "cancelled");

    let second_id = request_push_op(&host, "self-close-branch");
    host.notices.lock().unwrap().clear();
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({ "room_id": "r1", "closed": ["worker"] }),
    ));
    assert!(!host.notices.lock().unwrap().iter().any(|n| {
        n["session_id"] == "worker" && n["job_completion"]["id"] == second_id
    }));
}
