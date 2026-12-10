use dyna_room::types::Principal;
use dyna_session_contracts::ops::{PreparedToolGate, ToolGateOutcome};
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::tools::{InvokeToolRes, PreInvokePayload};
use serde_json::json;

use crate::api::make_op_id;
use crate::authority::load_room_view;
use crate::decide::{describe, notify_new_request};
use crate::domain::{
    canonical_json_sha256, compute_expires_at, is_expired, is_one_shot_tool_grant,
};
use crate::host::{Gate, Host, HostError, call_json, decode, encode};
use crate::integrations::{emit_event, emit_job_wait, is_service_not_found};
use crate::manifest::{ID, TOPIC_OP_RAN, TOPIC_OPS_CLASSIFY};
use crate::models::{
    ApprovalMode, ClassifyDecision, ClassifyGateSpec, ClassifyPayload, OpState, Operation,
};
use crate::store::{get_op_bucket, put_op_bucket, put_op_index};
use crate::ui;

enum GateOutcome {
    Consumed(Operation),
    Pending { op: Operation, deduplicated: bool },
}

struct GateContext<'a> {
    room_id: &'a str,
    payload: &'a PreInvokePayload,
    actor: Principal,
    spec: ClassifyGateSpec,
    args_sha256: String,
    now_ms: i64,
}

pub(crate) async fn handle_pre_invoke<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
) -> Result<Option<PreInvokePayload>, HostError> {
    let Some(room_id) = lookup_active_room(host, &payload.session_id).await? else {
        return Ok(None);
    };
    let req = ClassifyPayload {
        room_id: room_id.clone(),
        session_id: payload.session_id.clone(),
        tool_name: payload.tool_name.clone(),
        arguments: payload.arguments.clone(),
        decision: None,
    };
    let raw = host
        .emit_intercept(TOPIC_OPS_CLASSIFY, encode(&req)?)
        .await?;
    let classified: ClassifyPayload = decode(raw)?;
    match classified.decision {
        None => Ok(None),
        Some(ClassifyDecision::Refuse(refuse)) => {
            Ok(Some(halt_payload(payload, tool_err(&refuse.code, refuse.message))))
        }
        Some(ClassifyDecision::Gate(spec)) => {
            match handle_gate(host, gate, &payload, &room_id, spec).await? {
                ToolGateOutcome::Allow => Ok(None),
                ToolGateOutcome::Halt(res) => Ok(Some(halt_payload(payload, res))),
            }
        }
    }
}

async fn lookup_active_room<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    if session_id.trim().is_empty() {
        return Ok(None);
    }
    let req = GetNodeReq {
        session_id: session_id.to_owned(),
    };
    let node = match call_json::<_, _, SessionTreeNode>(host, SESSION_TREE, METHOD_GET_NODE, &req)
        .await
    {
        Ok(node) => node,
        Err(err)
            if err.code == "session_not_found"
                || err.code == "not_found"
                || is_service_not_found(&err) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    if !node.active || node.scope_id.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(node.scope_id))
}

/// A trusted tool owner supplies the gate for its own prepared effect. Unlike the
/// optional pre-invoke hook, an absent or inactive room session cannot pass.
pub(crate) async fn gate_prepared<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    request: PreparedToolGate,
) -> Result<ToolGateOutcome, HostError> {
    let scope = lookup_active_room(host, &request.session_id).await?;
    if scope.as_deref() != Some(request.room_id.as_str()) {
        return Err(HostError::new(
            "session_not_found",
            "no active session in this room",
        ));
    }
    let payload = PreInvokePayload {
        session_id: request.session_id,
        tool_name: request.tool_name,
        arguments: request.arguments,
        result: None,
    };
    handle_gate(host, gate, &payload, &request.room_id, request.gate).await
}

async fn handle_gate<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: &PreInvokePayload,
    room_id: &str,
    spec: ClassifyGateSpec,
) -> Result<ToolGateOutcome, HostError> {
    let actor = Principal::session(&payload.session_id);
    let view = load_room_view(host, room_id).await?;
    let ctx = GateContext {
        room_id,
        payload,
        actor,
        spec,
        args_sha256: canonical_json_sha256(&payload.arguments),
        now_ms: host.now_ms(),
    };
    if view.requester_runs(ctx.spec.class, &ctx.actor, &ctx.spec.kind) {
        for consumed in consume_matching_approved_locked(host, gate, &ctx).await? {
            emit_consumed(host, &consumed).await;
        }
        return Ok(ToolGateOutcome::Allow);
    }
    match consume_or_request_locked(host, gate, ctx).await? {
        GateOutcome::Consumed(consumed) => {
            emit_consumed(host, &consumed).await;
            Ok(ToolGateOutcome::Allow)
        }
        GateOutcome::Pending { op, deduplicated } => {
            let decider = if deduplicated {
                emit_job_wait(host, &payload.session_id, &op.id, op_wait_label(&op)).await?;
                view.derive_decider(&op)
            } else {
                let decider = notify_new_request(host, &op)
                    .await
                    .unwrap_or_else(|| view.derive_decider(&op));
                ui::emit_ui_updated(host, "op_submitted").await;
                decider
            };
            let waiting_on = describe(view.snap.as_ref(), &decider);
            let res = requested_res(&op, &waiting_on);
            Ok(ToolGateOutcome::Halt(res))
        }
    }
}

async fn emit_consumed<H: Host + ?Sized>(host: &H, consumed: &Operation) {
    emit_event(
        host,
        TOPIC_OP_RAN,
        json!({
            "op_id": &consumed.id,
            "room_id": &consumed.room_id,
            "state": consumed.state,
            "result": &consumed.result
        }),
    )
    .await;
    ui::emit_ui_updated(host, "op_consumed").await;
}

fn matches_approved_one_shot(op: &Operation, ctx: &GateContext<'_>) -> bool {
    op.state == OpState::Approved
        && !is_expired(op, ctx.now_ms)
        && is_one_shot_tool_grant(op)
        && op.tool_name == ctx.payload.tool_name
        && op.actor == ctx.actor
        && op.kind == ctx.spec.kind
        && op.args_sha256 == ctx.args_sha256
        && op.snapshot == ctx.spec.snapshot
}

fn matches_redeemable_one_shot(op: &Operation, ctx: &GateContext<'_>) -> bool {
    matches_approved_one_shot(op, ctx) && op.approval_mode == Some(ApprovalMode::Once)
}

async fn consume_matching_approved_locked<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    ctx: &GateContext<'_>,
) -> Result<Vec<Operation>, HostError> {
    let _hold = gate.hold().await;
    let mut bucket = get_op_bucket(host, ctx.room_id).await?;
    let mut consumed = Vec::new();
    for op in &mut bucket.ops {
        if matches_approved_one_shot(op, ctx) {
            op.state = OpState::Done;
            op.updated_at_ms = ctx.now_ms;
            consumed.push(op.clone());
        }
    }
    if !consumed.is_empty() {
        put_op_bucket(host, ctx.room_id, &bucket).await?;
    }
    Ok(consumed)
}

async fn consume_or_request_locked<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    ctx: GateContext<'_>,
) -> Result<GateOutcome, HostError> {
    let _hold = gate.hold().await;
    let mut bucket = get_op_bucket(host, ctx.room_id).await?;
    if let Some(op) = bucket
        .ops
        .iter_mut()
        .find(|op| matches_redeemable_one_shot(op, &ctx))
    {
        op.state = OpState::Done;
        op.updated_at_ms = ctx.now_ms;
        let consumed = op.clone();
        put_op_bucket(host, ctx.room_id, &bucket).await?;
        return Ok(GateOutcome::Consumed(consumed));
    }
    if let Some(existing) = bucket.ops.iter().find(|op| {
        op.state == OpState::Pending
            && !is_expired(op, ctx.now_ms)
            && op.room_id == ctx.room_id
            && op.actor == ctx.actor
            && op.kind == ctx.spec.kind
            && op.tool_name == ctx.payload.tool_name
            && op.args_sha256 == ctx.args_sha256
            && op.snapshot == ctx.spec.snapshot
    }) {
        return Ok(GateOutcome::Pending {
            op: existing.clone(),
            deduplicated: true,
        });
    }
    bucket.next_num += 1;
    let op_id = make_op_id(ctx.room_id, bucket.next_num);
    let expires_at_ms = compute_expires_at(ctx.now_ms, None)?;
    let room_id = ctx.room_id;
    let created = build_pending_op(op_id, expires_at_ms, ctx);
    if let Some(session_id) = created.actor.session_id() {
        emit_job_wait(host, session_id, &created.id, op_wait_label(&created)).await?;
    }
    bucket.ops.push(created.clone());
    put_op_bucket(host, room_id, &bucket).await?;
    put_op_index(host, &created.id, room_id).await?;
    Ok(GateOutcome::Pending {
        op: created,
        deduplicated: false,
    })
}

fn op_wait_label(op: &Operation) -> &str {
    if op.summary.is_empty() {
        op.kind.as_str()
    } else {
        op.summary.as_str()
    }
}

fn build_pending_op(id: String, expires_at_ms: i64, ctx: GateContext<'_>) -> Operation {
    Operation {
        id,
        room_id: ctx.room_id.to_owned(),
        kind: ctx.spec.kind,
        class: ctx.spec.class,
        state: OpState::Pending,
        actor: ctx.actor,
        requested_by: ID.to_owned(),
        args: ctx.payload.arguments.clone(),
        args_sha256: ctx.args_sha256,
        summary: ctx.spec.summary,
        tool_name: ctx.payload.tool_name.clone(),
        snapshot: ctx.spec.snapshot,
        card: ctx.spec.card,
        approval_mode: None,
        decider: None,
        decided_by: None,
        decision_reason: String::new(),
        result: None,
        created_at_ms: ctx.now_ms,
        updated_at_ms: ctx.now_ms,
        expires_at_ms,
        chain: Vec::new(),
        replay_key: None,
    }
}

fn halt_payload(mut payload: PreInvokePayload, res: InvokeToolRes) -> PreInvokePayload {
    payload.result = Some(res);
    payload
}

fn tool_err(code: &str, message: String) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: format!("error [{code}]"),
        output: message,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
        run_id: None,
        images: Vec::new(),
    }
}

fn requested_res(op: &Operation, waiting_on: &str) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: format!("requested ({})", op.id),
        output: json!({
            "status": "requested",
            "op_id": op.id,
            "kind": op.kind,
            "waiting_on": waiting_on
        })
        .to_string(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
        run_id: None,
        images: Vec::new(),
    }
}
