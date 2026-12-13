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
            approval_precondition: None,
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
fn pending_op_emits_job_wait_before_store_and_dedup_retry_heals_it() {
    let host = FakeHost::default();
    set_push_classifier(&host, "push feat");

    let op_id = request_push_op(&host, "feat");
    let waits = host.job_waits.lock().unwrap().clone();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].1, 0);
    assert!(!waits[0].2);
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
    let waits_after = host.job_waits.lock().unwrap().clone();
    assert_eq!(waits_after.len(), 2);
    assert!(waits_after[1].2);
    assert_eq!(waits_after[1].0["id"], op_id);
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

#[test]
fn reconcile_job_waits_reposts_denied_releases_self_withdraw_and_clears_orphans() {
    let host = FakeHost::default();
    set_push_classifier(&host, "push reconcile");

    let denied_id = request_push_op(&host, "b-denied");
    let _: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({ "id": &denied_id, "decision": "deny", "actor_session": "root" }),
        )
        .unwrap(),
    )
    .unwrap();

    let self_id = request_push_op(&host, "b-self");
    let _: OpWithdrawRes = decode(
        call(
            &host,
            "op_withdraw",
            json!({ "id": &self_id, "actor_session": "worker" }),
        )
        .unwrap(),
    )
    .unwrap();

    let pending_id = request_push_op(&host, "b-pending");

    host.notices.lock().unwrap().clear();
    host.releases.lock().unwrap().clear();
    *host.holds.lock().unwrap() = vec![
        json!({ "session_id": "worker", "kind": "job", "id": &denied_id }),
        json!({ "session_id": "worker", "kind": "job", "id": &self_id }),
        json!({ "session_id": "worker", "kind": "job", "id": &pending_id }),
        json!({ "session_id": "worker", "kind": "job", "id": "op_orphan_99" }),
    ];

    block_on(api::reconcile_job_waits(&host, &Gate::default())).unwrap();

    let notices = host.notices.lock().unwrap().clone();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["session_id"], "worker");
    assert_eq!(notices[0]["job_completion"]["id"], denied_id);
    assert_eq!(notices[0]["job_completion"]["status"], "cancelled");
    assert_eq!(
        notices[0]["dedupe_key"],
        format!("op_outcome:{denied_id}:Denied")
    );

    let releases = host.releases.lock().unwrap().clone();
    assert!(releases.iter().any(|r| r["id"] == self_id && r["kind"] == "job"));
    assert!(releases.iter().any(|r| r["id"] == "op_orphan_99" && r["kind"] == "job"));
    assert!(!releases.iter().any(|r| r["id"] == pending_id));
    assert!(!releases.iter().any(|r| r["id"] == denied_id));
}

#[test]
fn job_wait_error_fails_pre_invoke_without_persisting_op() {
    let host = FakeHost::default();
    set_push_classifier(&host, "push fail");
    *host.job_wait_error.lock().unwrap() =
        Some(HostError::new("storage_error", "resp hold write failed"));

    let err = block_on(handle_pre_invoke(
        &host,
        &Gate::default(),
        PreInvokePayload {
            session_id: "worker".to_owned(),
            tool_name: "push".to_owned(),
            arguments: json!({ "branch": "broken" }),
            result: None,
        },
    ))
    .unwrap_err();
    assert_eq!(err.code, "storage_error");
    let ops: OpListRes = decode(
        call(&host, "op_list", json!({ "room_id": "r1", "all": true })).unwrap(),
    )
    .unwrap();
    assert!(ops.operations.is_empty());

    *host.job_wait_error.lock().unwrap() =
        Some(HostError::new("service_not_found", "no rooms plugin"));
    let op_id = request_push_op(&host, "allowed-without-rooms");
    assert!(op_id.starts_with("op_"));
}

#[cfg(feature = "native")]
#[tokio::test]
async fn reconcile_job_waits_waits_on_gate_while_op_is_persisting() {
    use std::sync::Arc;

    let host = Arc::new(FakeHost::default());
    let gate = Arc::new(Gate::default());
    let op_id = "op_r1_1";
    host.holds
        .lock()
        .unwrap()
        .push(json!({ "session_id": "worker", "kind": "job", "id": op_id }));

    let hold = gate.hold().await;
    let host_bg = Arc::clone(&host);
    let gate_bg = Arc::clone(&gate);
    let task = tokio::spawn(async move {
        api::reconcile_job_waits(host_bg.as_ref(), gate_bg.as_ref())
            .await
            .unwrap();
    });
    tokio::task::yield_now().await;
    assert!(host.releases.lock().unwrap().is_empty());

    let bucket = json!({
        "next_num": 1,
        "ops": [{
            "id": op_id,
            "room_id": "r1",
            "kind": "github.push",
            "class": "delegated",
            "state": "pending",
            "actor": { "kind": "session", "session": "worker" },
            "requested_by": "dyna.ops",
            "args": { "branch": "feat" },
            "args_sha256": "abc",
            "summary": "push feat",
            "tool_name": "push",
            "created_at_ms": 1000,
            "updated_at_ms": 1000,
            "expires_at_ms": 2000000
        }]
    });
    {
        let mut kv = host.kv.lock().unwrap();
        kv.insert((NS_ROOM_OPS.to_owned(), "room:r1".to_owned()), bucket);
        kv.insert(
            (NS_OP_INDEX.to_owned(), op_index_key(op_id)),
            json!({ "room_id": "r1" }),
        );
    }
    drop(hold);
    task.await.unwrap();
    assert!(host.releases.lock().unwrap().is_empty());
    assert!(host.notices.lock().unwrap().is_empty());
}
