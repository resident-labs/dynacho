use std::collections::BTreeSet;

use dyna_room::types::Principal;
use dyna_session_contracts::{JobCompletion, JobCompletionStatus};
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use serde_json::{Value, json};

use crate::authority::{self, GrantReq, Request, RoomView, load_room_view};
use crate::domain::{
    RoomTreeSnapshot, is_expired, is_one_shot_tool_grant, resolve_action_actor,
};
use crate::host::{Gate, Host, HostError, call_json};
use crate::integrations::{emit_event, load_room_tree, post_job_completion_notice, post_notice};
use crate::manifest::{TOPIC_OP_DECIDED, TOPIC_OP_RAN};
use crate::models::{
    ApprovalMode, ChainEntry, Decision, OpDecideReq, OpDecideRes, OpResult, OpState, Operation,
};
use crate::question_climb;
use crate::store::{get_op_bucket, get_op_index, put_op_bucket};
use crate::ui;

pub(crate) fn name(snap: Option<&RoomTreeSnapshot>, id: &str) -> String {
    snap.map_or_else(|| id.to_owned(), |snap| snap.label(id))
}

pub(crate) fn describe(snap: Option<&RoomTreeSnapshot>, principal: &Principal) -> String {
    match principal {
        Principal::Session { session } => name(snap, session),
        Principal::Owner => "the owner".to_owned(),
        _ => "a service".to_owned(),
    }
}

fn chain_suffix(snap: Option<&RoomTreeSnapshot>, op: &Operation) -> String {
    if op.chain.is_empty() {
        return String::new();
    }
    let names: Vec<String> = op
        .chain
        .iter()
        .map(|entry| name(snap, &entry.session))
        .collect();
    format!(" Forwarded by {}.", names.join(", "))
}

fn asks(snap: Option<&RoomTreeSnapshot>, op: &Operation) -> String {
    let requester = op
        .actor
        .session_id()
        .map_or_else(|| "someone".to_owned(), |id| name(snap, id));
    let what = if op.summary.is_empty() {
        op.kind.as_str()
    } else {
        op.summary.as_str()
    };
    format!(
        "{requester} asks: {what}; answer with op decide allow, deny or forward (operation {})",
        op.id
    )
}

pub(crate) async fn notify_decider<H: Host + ?Sized>(
    host: &H,
    snap: Option<&RoomTreeSnapshot>,
    (req, head): (&impl Request, String),
    decider: &Principal,
) {
    let mut text = head;
    if let Some(last) = req.chain().last() {
        text.push_str(&format!("; forwarded by {}", name(snap, &last.session)));
        if !last.reason.is_empty() {
            text.push_str(&format!(": {}", last.reason));
        }
    }
    match decider {
        Principal::Session { session } => {
            post_notice(host, req.room_id(), Some(session), &text).await;
        }
        _ if !req.chain().is_empty() => {
            post_notice(
                host,
                req.room_id(),
                None,
                &format!("{text}; it waits for the owner"),
            )
            .await;
        }
        _ => {}
    }
}

pub(crate) async fn notify_new_request<H: Host + ?Sized>(
    host: &H,
    op: &Operation,
) -> Option<Principal> {
    let view = load_room_view(host, &op.room_id).await.ok()?;
    let decider = view.derive_decider(op);
    let snap = view.snap.as_ref();
    notify_decider(host, snap, (op, asks(snap, op)), &decider).await;
    Some(decider)
}

pub(crate) async fn notify_decider_changes<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    closed: &BTreeSet<String>,
) {
    let (Ok(view), Ok(bucket)) = (
        load_room_view(host, room_id).await,
        get_op_bucket(host, room_id).await,
    ) else {
        return;
    };
    let now = host.now_ms();
    for op in bucket
        .ops
        .iter()
        .filter(|op| op.state == OpState::Pending && !is_expired(op, now))
    {
        let after = view.derive_decider(op);
        if view.derive_decider_before_close(op, closed) != after {
            let snap = view.snap.as_ref();
            notify_decider(host, snap, (op, asks(snap, op)), &after).await;
        }
    }
    question_climb::notify_decider_changes(host, room_id, &view, closed).await;
}

pub(crate) async fn notify_op_outcome<H: Host + ?Sized>(host: &H, op: &Operation) {
    let Some(target) = op.actor.session_id() else {
        return;
    };
    let snap = load_room_tree(host, &op.room_id).await.ok().flatten();
    let snap = snap.as_ref();
    let who = op
        .decided_by
        .as_ref()
        .map_or_else(|| "the owner".to_owned(), |p| describe(snap, p));
    let head = format!("Operation {} ({})", op.id, op.kind);
    let chain = chain_suffix(snap, op);
    let text = match op.state {
        OpState::Approved if is_one_shot_tool_grant(op) => format!(
            "{head} approved by {who}; call {} again with the same arguments.{chain}",
            op.tool_name
        ),
        OpState::Done => format!("{head} allowed by {who} and completed.{chain}"),
        OpState::Failed => {
            let reason = op
                .result
                .as_ref()
                .map_or("execution failed", |r| r.summary.as_str());
            format!("{head} allowed by {who} but failed: {reason}{chain}")
        }
        OpState::Denied => {
            let why = if op.decision_reason.is_empty() {
                String::new()
            } else {
                format!(": {}", op.decision_reason)
            };
            format!("{head} denied by {who}{why}.{chain}")
        }
        OpState::Withdrawn => format!("{head} withdrawn."),
        OpState::Expired => format!("{head} expired before anyone decided.{chain}"),
        _ => return,
    };
    if is_one_shot_tool_grant(op) {
        let status = match op.state {
            OpState::Approved | OpState::Done => JobCompletionStatus::Finished,
            OpState::Denied | OpState::Expired | OpState::Withdrawn | OpState::Failed => {
                JobCompletionStatus::Cancelled
            }
            _ => return,
        };
        post_job_completion_notice(
            host,
            &op.room_id,
            target,
            &text,
            JobCompletion {
                id: op.id.clone(),
                status,
            },
        )
        .await;
    } else {
        post_notice(host, &op.room_id, Some(target), &text).await;
    }
}

fn grants_standing_authority(req: &OpDecideReq, op: &Operation, view: &RoomView) -> bool {
    req.decision == Decision::Allow
        && req.grant
        && !op.room_id.is_empty()
        && op
            .actor
            .session_id()
            .is_some_and(|requester| !view.is_root(requester))
}

async fn maybe_grant<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: &OpDecideReq,
    decided: &Operation,
    view: &RoomView,
) -> Result<(), HostError> {
    if is_one_shot_tool_grant(decided) || !grants_standing_authority(req, decided, view) {
        return Ok(());
    }
    let Some(requester) = decided.actor.session_id() else {
        return Ok(());
    };
    authority::handle_grant(
        host,
        gate,
        GrantReq {
            room_id: decided.room_id.clone(),
            actor_session: req.actor_session.clone(),
            session: requester.to_owned(),
            kinds: vec![decided.kind.clone()],
        },
    )
    .await?;
    Ok(())
}

pub(crate) async fn handle_op_decide<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: OpDecideReq,
) -> Result<OpDecideRes, HostError> {
    if req.grant && req.decision != Decision::Allow {
        return Err(HostError::new(
            "invalid_input",
            "grant is only valid with allow",
        ));
    }
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let idx = get_op_index(host, &req.id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("operation '{}' not found", req.id)))?;
    let view = load_room_view(host, &idx.room_id).await?;
    let decided = decide_op(host, gate, &idx.room_id, (&req, &actor, &view)).await?;
    emit_event(
        host,
        TOPIC_OP_DECIDED,
        json!({
            "op_id": &decided.id,
            "room_id": &decided.room_id,
            "state": decided.state,
            "decision": req.decision,
            "decided_by": &actor,
            "reason": &req.reason
        }),
    )
    .await;
    maybe_grant(host, gate, &req, &decided, &view).await?;
    let operation = finish_op_decision(host, (&req, &actor, &view), decided).await?;
    ui::emit_ui_updated(host, "op_decided").await;
    Ok(OpDecideRes { operation })
}

async fn finish_op_decision<H: Host + ?Sized>(
    host: &H,
    call: (&OpDecideReq, &Principal, &RoomView),
    decided: Operation,
) -> Result<Operation, HostError> {
    let (req, actor, view) = call;
    match req.decision {
        Decision::Allow => {
            if decided.state == OpState::Done {
                emit_event(
                    host,
                    TOPIC_OP_RAN,
                    json!({
                        "op_id": &decided.id,
                        "room_id": &decided.room_id,
                        "state": decided.state,
                        "result": &decided.result
                    }),
                )
                .await;
            }
            notify_op_outcome(host, &decided).await;
            Ok(decided)
        }
        Decision::Deny => {
            notify_op_outcome(host, &decided).await;
            Ok(decided)
        }
        Decision::Forward => {
            let next = view.derive_decider(&decided);
            let snap = view.snap.as_ref();
            notify_decider(host, snap, (&decided, asks(snap, &decided)), &next).await;
            if let (Some(requester), Some(decider), Some(snap)) =
                (decided.actor.session_id(), actor.session_id(), snap)
                && let Some(name) = snap.names.get(decider).filter(|name| !name.is_empty())
            {
                let event = AppendEventReq {
                    session_id: requester.to_owned(),
                    kind: "activity".to_owned(),
                    payload: json!({"text": format!("{name} forwarded your request")}),
                };
                let _ = call_json::<_, _, Value>(host, services::SESSION, "append_event", &event)
                    .await;
            }
            Ok(decided)
        }
    }
}

pub(crate) fn check_forward(
    req: &impl Request,
    actor: &Principal,
    view: &RoomView,
) -> Result<(), HostError> {
    if matches!(actor, Principal::Owner) || view.derive_decider(req) == Principal::Owner {
        return Err(HostError::new(
            "forbidden",
            "the owner decides this; it cannot be forwarded",
        ));
    }
    Ok(())
}

async fn decide_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    room_id: &str,
    call: (&OpDecideReq, &Principal, &RoomView),
) -> Result<Operation, HostError> {
    let (req, actor, view) = call;
    let _hold = gate.hold().await;
    let mut bucket = get_op_bucket(host, room_id).await?;
    let Some(op) = bucket.ops.iter_mut().find(|o| o.id == req.id) else {
        return Err(HostError::new(
            "not_found",
            format!("operation '{}' not found", req.id),
        ));
    };
    if !view.can_decide(op, actor) {
        return Err(HostError::new(
            "forbidden",
            "actor cannot decide this operation",
        ));
    }
    if op.state != OpState::Pending {
        return Err(HostError::new("conflict", "operation is not pending"));
    }
    let now = host.now_ms();
    if is_expired(op, now) {
        return Err(HostError::new("conflict", "operation has expired"));
    }
    if req.decision == Decision::Forward {
        check_forward(op, actor, view)?;
    }
    op.updated_at_ms = now;
    match (req.decision, actor.session_id()) {
        (Decision::Forward, Some(session)) => op.chain.push(ChainEntry {
            session: session.to_owned(),
            action: Decision::Forward,
            at_ms: now,
            reason: req.reason.clone(),
        }),
        (Decision::Allow, _) => {
            apply_allow(host, op, (req, actor, view)).await?;
        }
        _ => {
            op.state = OpState::Denied;
            op.decided_by = Some(actor.clone());
            op.decision_reason = req.reason.clone();
        }
    }
    let snapshot = op.clone();
    put_op_bucket(host, room_id, &bucket).await?;
    Ok(snapshot)
}

async fn apply_allow<H: Host + ?Sized>(
    host: &H,
    op: &mut Operation,
    call: (&OpDecideReq, &Principal, &RoomView),
) -> Result<(), HostError> {
    let (req, actor, view) = call;
    if is_one_shot_tool_grant(op) {
        if grants_standing_authority(req, op, view) {
            if let Some(requester) = op.actor.session_id() {
                let grant_req = GrantReq {
                    room_id: op.room_id.clone(),
                    actor_session: req.actor_session.clone(),
                    session: requester.to_owned(),
                    kinds: vec![op.kind.clone()],
                };
                authority::grant_locked(host, view, actor, &grant_req).await?;
            }
            op.approval_mode = Some(ApprovalMode::Grant);
        } else {
            op.approval_mode = Some(ApprovalMode::Once);
        }
        op.state = OpState::Approved;
    } else {
        op.state = OpState::Done;
        op.result = Some(OpResult {
            ok: true,
            summary: "approved".to_owned(),
            cause: String::new(),
            output: Value::Null,
        });
    }
    op.decided_by = Some(actor.clone());
    op.decision_reason = req.reason.clone();
    Ok(())
}
