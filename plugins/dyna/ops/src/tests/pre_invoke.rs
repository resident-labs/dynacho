#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use dyna_session_contracts::{BoxedRequestStatus, RequestOutcome};
use nacho_contracts::tools::PreInvokePayload;
use serde_json::{Value, json};

use super::*;
use crate::authority::{AuthorityReq, GrantReq, handle_authority, handle_grant, handle_revoke};
use crate::boxed_request;
use crate::manifest::{TOPIC_OP_RAN, TOPIC_OPS_CLASSIFY};
use crate::models::{
    ApprovalMode, ClassifyDecision, ClassifyGateSpec, ClassifyPayload, ClassifyRefuse, OpCard,
    OpClass,
};
use crate::pre_invoke::handle_pre_invoke;

fn set_gate_classifier(host: &FakeHost, snapshot: Option<&str>) {
    set_classifier_with_precondition(host, snapshot, None);
}

fn set_classifier_with_precondition(
    host: &FakeHost,
    snapshot: Option<&str>,
    precondition: Option<Box<nacho_contracts::tools::InvokeToolRes>>,
) {
    let snap = snapshot.map(str::to_owned);
    host.set_classifier(Box::new(move |topic, data| {
        assert_eq!(topic, TOPIC_OPS_CLASSIFY);
        let mut payload: ClassifyPayload = decode(data)?;
        if payload.tool_name != "hostexec" {
            return encode(&payload);
        }
        payload.decision = Some(ClassifyDecision::Gate(ClassifyGateSpec {
            approval_precondition: precondition.clone(),
            kind: "machine.exec.mch_1".to_owned(),
            class: OpClass::Delegated,
            summary: "hostexec ovh (mch_1)".to_owned(),
            card: Some(OpCard {
                title: "Run command on ovh".to_owned(),
                body: String::new(),
                details: json!({ "command": payload.arguments["command"] }),
            }),
            snapshot: snap.clone(),
        }));
        encode(&payload)
    }));
}

fn invoke_pre(host: &FakeHost, session_id: &str, tool_name: &str, arguments: Value) -> Option<PreInvokePayload> {
    block_on(handle_pre_invoke(
        host,
        &Gate::default(),
        PreInvokePayload {
            session_id: session_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments,
            result: None,
        },
    ))
    .unwrap()
}

fn list_all_ops(host: &FakeHost) -> Vec<Operation> {
    let res: OpListRes = decode(
        call(host, "op_list", json!({ "room_id": "r1", "all": true })).unwrap(),
    )
    .unwrap();
    res.operations
}

fn allow_as_root(host: &FakeHost, op_id: &str) -> Operation {
    let res: OpDecideRes = decode(
        call(
            host,
            "op_decide",
            json!({
                "id": op_id,
                "decision": "allow",
                "reason": "ok",
                "actor_session": "root"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    res.operation
}

#[test]
fn pre_invoke_passes_root_without_creating_op() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));

    let outcome = invoke_pre(
        &host,
        "root",
        "hostexec",
        json!({ "action": "run", "machine": "ovh", "command": "uname" }),
    );
    assert!(outcome.is_none());
    assert!(list_all_ops(&host).is_empty());
}

#[test]
fn pre_invoke_halts_on_refuse_without_creating_op() {
    let host = FakeHost::default();
    host.set_classifier(Box::new(|_, data| {
        let mut payload: ClassifyPayload = decode(data)?;
        payload.decision = Some(ClassifyDecision::Refuse(ClassifyRefuse {
            code: "not_eligible".to_owned(),
            message: "machine not eligible".to_owned(),
        }));
        encode(&payload)
    }));

    let halted = invoke_pre(
        &host,
        "worker",
        "hostexec",
        json!({ "action": "run", "machine": "ovh", "command": "uname" }),
    )
    .expect("expected halt");
    let res = halted.result.expect("expected InvokeToolRes");
    assert!(!res.ok);
    assert_eq!(res.summary, "error [not_eligible]");
    assert_eq!(res.output, "machine not eligible");
    assert!(list_all_ops(&host).is_empty());
}

fn requested_op_id(halted: PreInvokePayload) -> (String, Value) {
    let res = halted.result.expect("expected result");
    assert!(res.ok);
    let body: Value = serde_json::from_str(&res.output).unwrap();
    let op_id = body["op_id"].as_str().unwrap().to_owned();
    assert_eq!(res.summary, format!("requested ({op_id})"));
    (op_id, body)
}

#[test]
fn pre_invoke_pending_approve_wake_and_one_shot_consume() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname -a" });

    let halted = invoke_pre(&host, "worker", "hostexec", args.clone()).expect("expected halt");
    assert_eq!(halted.session_id, "worker");
    assert_eq!(halted.tool_name, "hostexec");
    assert_eq!(halted.arguments, args);
    let (op_id, body) = requested_op_id(halted);
    assert_eq!(body["status"], "requested");
    assert_eq!(body["kind"], "machine.exec.mch_1");
    assert_eq!(body["waiting_on"], "root");

    let deduped = invoke_pre(&host, "worker", "hostexec", args.clone()).expect("expected dedup halt");
    assert_eq!(requested_op_id(deduped).0, op_id);
    assert_eq!(list_all_ops(&host).len(), 1);

    let approved = allow_as_root(&host, &op_id);
    assert_eq!(approved.state, OpState::Approved);
    let notices = host.notices.lock().unwrap().clone();
    assert!(notices.iter().any(|n| {
        n["session_id"] == "worker"
            && n["text"]
                .as_str()
                .unwrap_or("")
                .contains("approved by root; call hostexec again with the same arguments.")
    }));

    assert!(invoke_pre(&host, "worker", "hostexec", args.clone()).is_none());
    let got: OpGetRes = decode(call(&host, "op_get", json!({ "id": op_id })).unwrap()).unwrap();
    assert_eq!(got.operation.state, OpState::Done);
    assert!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, data)| topic == TOPIC_OP_RAN && data["op_id"] == op_id)
    );

    let third = invoke_pre(&host, "worker", "hostexec", args).expect("one-shot grant must not repeat");
    assert_ne!(requested_op_id(third).0, op_id);
}

#[test]
fn unmet_precondition_returns_before_consuming_a_matching_one_shot() {
    let host = FakeHost::default();
    let args = json!({ "peer": "peer-1" });
    set_gate_classifier(&host, Some("peer-1"));
    let pending = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let id = requested_op_id(pending).0;
    allow_as_root(&host, &id);
    let result = decode(json!({ "ok": true, "summary": "retry", "output": "choose a peer" })).unwrap();
    set_classifier_with_precondition(&host, Some("peer-1"), Some(result));
    let reply = invoke_pre(&host, "worker", "hostexec", args).unwrap().result.unwrap();
    assert_eq!(reply.summary, "retry");
    let ops = list_all_ops(&host);
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].state, OpState::Approved);
}

#[test]
fn pre_invoke_changed_args_or_snapshot_creates_new_request() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let op_id = serde_json::from_str::<Value>(&halted.result.unwrap().output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let approved = allow_as_root(&host, &op_id);
    assert_eq!(approved.state, OpState::Approved);

    let diff_args = json!({ "action": "run", "machine": "ovh", "command": "id" });
    let halted_args = invoke_pre(&host, "worker", "hostexec", diff_args).expect("changed args must halt");
    let new_id_1 = serde_json::from_str::<Value>(&halted_args.result.unwrap().output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_id_1, op_id);

    set_gate_classifier(&host, Some("peer-2"));
    let halted_snap = invoke_pre(&host, "worker", "hostexec", args).expect("changed snapshot must halt");
    let new_id_2 = serde_json::from_str::<Value>(&halted_snap.result.unwrap().output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_id_2, op_id);
    assert_ne!(new_id_2, new_id_1);

    let orig: OpGetRes = decode(call(&host, "op_get", json!({ "id": op_id })).unwrap()).unwrap();
    assert_eq!(orig.operation.state, OpState::Approved);
}

#[test]
fn closed_requester_and_expiry_clean_up_unconsumed_approved_grant() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted1 = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let op1 = serde_json::from_str::<Value>(&halted1.result.unwrap().output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(allow_as_root(&host, &op1).state, OpState::Approved);

    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({ "room_id": "r1", "closed": ["worker"] }),
    ));
    let got1: OpGetRes = decode(call(&host, "op_get", json!({ "id": op1 })).unwrap()).unwrap();
    assert_eq!(got1.operation.state, OpState::Withdrawn);

    let halted2 = invoke_pre(&host, "sibling", "hostexec", args).unwrap();
    let op2 = serde_json::from_str::<Value>(&halted2.result.unwrap().output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let approved2 = allow_as_root(&host, &op2);
    assert_eq!(approved2.state, OpState::Approved);

    let exp: OpExpireRes = decode(
        call(&host, "op_expire", json!({ "now_ms": approved2.expires_at_ms + 1 })).unwrap(),
    )
    .unwrap();
    assert!(exp.expired.contains(&op2));
    let got2: OpGetRes = decode(call(&host, "op_get", json!({ "id": op2 })).unwrap()).unwrap();
    assert_eq!(got2.operation.state, OpState::Expired);
}

fn allow_with_grant_as_root(host: &FakeHost, op_id: &str) -> Operation {
    let res: OpDecideRes = decode(
        call(
            host,
            "op_decide",
            json!({
                "id": op_id,
                "decision": "allow",
                "reason": "grant",
                "actor_session": "root",
                "grant": true
            }),
        )
        .unwrap(),
    )
    .unwrap();
    res.operation
}

#[test]
fn boxed_request_status_returns_approved_for_one_shot_and_expired_after_deadline() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted = invoke_pre(&host, "worker", "hostexec", args).unwrap();
    let (op_id, _) = requested_op_id(halted);

    let pending = block_on(boxed_request::status(
        &host,
        BoxedRequestStatus {
            session_id: "worker".to_owned(),
            id: op_id.clone(),
            outcome: None,
        },
    ))
    .unwrap();
    assert!(matches!(pending.outcome, Some(RequestOutcome::Pending)));

    let approved = allow_as_root(&host, &op_id);
    assert_eq!(approved.state, OpState::Approved);

    let ready = block_on(boxed_request::status(
        &host,
        BoxedRequestStatus {
            session_id: "worker".to_owned(),
            id: op_id.clone(),
            outcome: None,
        },
    ))
    .unwrap();
    let outcome = ready.outcome.expect("expected approved outcome");
    assert_eq!(
        serde_json::to_value(&outcome).unwrap(),
        json!({
            "state": "approved",
            "tool_name": "hostexec",
            "message": "approved, call `hostexec` again with the same arguments"
        })
    );

    host.now.store(approved.expires_at_ms + 1, Ordering::SeqCst);
    let expired = block_on(boxed_request::status(
        &host,
        BoxedRequestStatus {
            session_id: "worker".to_owned(),
            id: op_id,
            outcome: None,
        },
    ))
    .unwrap();
    assert!(matches!(expired.outcome, Some(RequestOutcome::Expired)));
}

#[test]
fn allow_with_grant_mints_only_standing_grant_and_revoke_re_gates() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let (op_id, _) = requested_op_id(halted);

    let decided = allow_with_grant_as_root(&host, &op_id);
    assert_eq!(decided.state, OpState::Approved);
    let notices = host.notices.lock().unwrap().clone();
    assert!(notices.iter().any(|n| {
        n["session_id"] == "worker"
            && n["text"]
                .as_str()
                .unwrap_or("")
                .contains("approved by root; call hostexec again with the same arguments.")
    }));

    assert!(invoke_pre(&host, "worker", "hostexec", args.clone()).is_none());
    let got: OpGetRes = decode(call(&host, "op_get", json!({ "id": op_id })).unwrap()).unwrap();
    assert_eq!(got.operation.state, OpState::Done);

    block_on(handle_revoke(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "worker".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();

    let after_revoke = invoke_pre(&host, "worker", "hostexec", args)
        .expect("after revoking standing grant, call must be gated again");
    assert_ne!(requested_op_id(after_revoke).0, op_id);
}

#[test]
fn separate_op_grant_consumes_approved_one_shot_so_revoke_re_gates() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let (op_id, _) = requested_op_id(halted);
    assert_eq!(allow_as_root(&host, &op_id).state, OpState::Approved);

    block_on(handle_grant(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "worker".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();

    assert!(invoke_pre(&host, "worker", "hostexec", args.clone()).is_none());
    let got: OpGetRes = decode(call(&host, "op_get", json!({ "id": op_id })).unwrap()).unwrap();
    assert_eq!(got.operation.state, OpState::Done);

    block_on(handle_revoke(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "worker".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();

    let after_revoke = invoke_pre(&host, "worker", "hostexec", args)
        .expect("consumed one-shot must not survive standing grant revoke");
    assert_ne!(requested_op_id(after_revoke).0, op_id);
}

fn boxed_status(host: &FakeHost, session_id: &str, id: &str) -> Value {
    let res = block_on(boxed_request::status(
        host,
        BoxedRequestStatus {
            session_id: session_id.to_owned(),
            id: id.to_owned(),
            outcome: None,
        },
    ))
    .unwrap();
    serde_json::to_value(res.outcome.expect("expected outcome")).unwrap()
}

#[test]
fn allow_with_grant_boxed_status_and_revoke_after_retry() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted_grant = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let (grant_op_id, _) = requested_op_id(halted_grant);
    let decided = allow_with_grant_as_root(&host, &grant_op_id);
    assert_eq!(decided.state, OpState::Approved);

    let auth = block_on(handle_authority(
        &host,
        AuthorityReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: Some("worker".to_owned()),
        },
    ))
    .unwrap();
    assert!(auth.patterns.contains(&"machine.exec.mch_1".to_owned()));

    assert_eq!(
        boxed_status(&host, "worker", &grant_op_id),
        json!({
            "state": "approved",
            "tool_name": "hostexec",
            "message": "approved, call `hostexec` again with the same arguments"
        })
    );

    assert!(invoke_pre(&host, "worker", "hostexec", args.clone()).is_none());
    assert_eq!(
        boxed_status(&host, "worker", &grant_op_id),
        json!({ "state": "allowed", "result": null })
    );

    block_on(handle_revoke(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "worker".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();
    let after_revoke_post_retry = invoke_pre(&host, "worker", "hostexec", args)
        .expect("revoke after retry must re-gate");
    assert_ne!(requested_op_id(after_revoke_post_retry).0, grant_op_id);
}

#[test]
fn revoke_before_retry_does_not_allow_grant_receipt_to_authorize_dispatch() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted_early = invoke_pre(&host, "sibling", "hostexec", args.clone()).unwrap();
    let (early_op_id, _) = requested_op_id(halted_early);
    let decided = allow_with_grant_as_root(&host, &early_op_id);
    assert_eq!(decided.state, OpState::Approved);
    assert_eq!(decided.approval_mode, Some(ApprovalMode::Grant));

    block_on(handle_revoke(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "sibling".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();
    let after_revoke_pre_retry = invoke_pre(&host, "sibling", "hostexec", args.clone())
        .expect("grant receipt must not authorize dispatch after standing grant revoke");
    let (second_op_id, _) = requested_op_id(after_revoke_pre_retry);
    assert_ne!(second_op_id, early_op_id);

    let reapproved = allow_with_grant_as_root(&host, &second_op_id);
    assert_eq!(reapproved.state, OpState::Approved);
    assert_eq!(reapproved.approval_mode, Some(ApprovalMode::Grant));

    assert!(invoke_pre(&host, "sibling", "hostexec", args).is_none());
    for id in [&early_op_id, &second_op_id] {
        let got: OpGetRes = decode(call(&host, "op_get", json!({ "id": id })).unwrap()).unwrap();
        assert_eq!(got.operation.state, OpState::Done);
        assert_eq!(
            boxed_status(&host, "sibling", id),
            json!({ "state": "allowed", "result": null })
        );
    }
}

#[test]
fn revoking_leads_authority_blocks_workers_grant_receipt_retry() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    block_on(handle_grant(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "lead".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();

    let halted = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let (op_id, _) = requested_op_id(halted);
    let decided: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({
                "id": op_id,
                "decision": "allow",
                "reason": "lead grants worker",
                "actor_session": "lead",
                "grant": true
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Approved);
    assert_eq!(decided.operation.approval_mode, Some(ApprovalMode::Grant));

    block_on(handle_revoke(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "lead".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();

    let after_lead_revoke = invoke_pre(&host, "worker", "hostexec", args)
        .expect("revoking lead authority must re-gate worker even with a Grant receipt");
    assert_ne!(requested_op_id(after_lead_revoke).0, op_id);
}

#[test]
fn revoking_standing_grant_leaves_unrelated_once_one_shot_redeemable() {
    let host = FakeHost::default();
    set_gate_classifier(&host, Some("peer-1"));
    let args = json!({ "action": "run", "machine": "ovh", "command": "uname" });

    let halted = invoke_pre(&host, "worker", "hostexec", args.clone()).unwrap();
    let (op_id, _) = requested_op_id(halted);
    let once = allow_as_root(&host, &op_id);
    assert_eq!(once.state, OpState::Approved);
    assert_eq!(once.approval_mode, Some(ApprovalMode::Once));

    block_on(handle_grant(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "worker".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();
    block_on(handle_revoke(
        &host,
        &Gate::default(),
        GrantReq {
            room_id: "r1".to_owned(),
            actor_session: Some("root".to_owned()),
            session: "worker".to_owned(),
            kinds: vec!["machine.exec.mch_1".to_owned()],
        },
    ))
    .unwrap();

    let still_approved: OpGetRes = decode(call(&host, "op_get", json!({ "id": op_id })).unwrap()).unwrap();
    assert_eq!(still_approved.operation.state, OpState::Approved);
    assert!(invoke_pre(&host, "worker", "hostexec", args).is_none());
    let consumed: OpGetRes = decode(call(&host, "op_get", json!({ "id": op_id })).unwrap()).unwrap();
    assert_eq!(consumed.operation.state, OpState::Done);
}
