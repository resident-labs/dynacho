use std::collections::BTreeSet;

use dyna_room::types::Principal;
use serde_json::{Value, json};

use crate::authority::{self, load_room_view};
use crate::decide::{
    handle_op_decide, notify_decider_changes, notify_new_request, notify_op_outcome,
};
use crate::domain::{
    DedupKey, can_view_room, can_withdraw, canonical_json_sha256, compute_expires_at,
    expire_pending_in_bucket, find_live_pending_dedup, is_expired, op_targets_closed_session,
    recover_interrupted_in_bucket, request_scope, resolve_action_actor, resolve_submit_actor,
    should_run_immediately, sort_questions_for_list, validate_client_id, validate_question_text,
};
use crate::host::{Gate, Host, HostError, decode, encode};
use crate::integrations::{
    emit_event, invoke_execute_approved, resp_release_question, schedule_tick,
};
use crate::manifest::{
    SERVICE, TOPIC_OP_DECIDED, TOPIC_OP_RAN, TOPIC_QUESTION_WITHDRAWN, TOPIC_SESSION_CLOSED,
    TOPIC_TICK, TOPIC_TRANSFERRED,
};
use crate::models::{
    ExecuteApprovedReq, LinkEnvelope, OpClass, OpExpireReq, OpExpireRes, OpGetReq, OpGetRes,
    OpListReq, OpListRes, OpResult, OpState, OpSubmitReq, OpSubmitRes, OpWithdrawReq,
    OpWithdrawRes, Operation, QuestionAskReq, QuestionAskRes, QuestionListReq, QuestionListRes,
    QuestionRecord, QuestionState, SessionClosedEvent, TransferredEvent,
};
use crate::question_climb;
use crate::store::{
    get_op_bucket, get_op_index, get_operation, get_question_index, get_room_questions, list_op_buckets,
    list_room_questions, put_op_bucket, put_op_index, put_question_index, put_room_questions,
    replay_key,
};
use crate::tools;
use crate::ui;

pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    if meta.method == "render_ui" {
        return encode(&ui::render_ui(host, decode(input)?).await?);
    }
    if meta.method == "ui_action" {
        return encode(&ui::handle_action(host, gate, decode(input)?).await);
    }
    dispatch_method(host, gate, meta.method, input).await
}

pub(crate) async fn on_approval_check<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    input: Value,
) -> Result<Value, HostError> {
    encode(&handle_op_submit(host, gate, decode(input)?).await?)
}

pub(crate) async fn on_approval_status<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    input: Value,
) -> Result<Value, HostError> {
    match input.get("action").and_then(Value::as_str) {
        Some("get") => match handle_op_get(host, decode(input)?).await {
            Ok(res) => Ok(json!({ "found": true, "operation": res.operation })),
            Err(err) if err.code == "not_found" => Ok(json!({ "found": false })),
            Err(err) => Err(err),
        },
        Some("withdraw") => {
            let _ = handle_op_withdraw(host, gate, decode(input)?).await;
            Ok(json!({ "ok": true }))
        }
        _ => Err(HostError::new(
            "invalid_argument",
            "approval status action must be 'get' or 'withdraw'",
        )),
    }
}

async fn dispatch_method<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "op_submit" => encode(&handle_op_submit(host, gate, decode(input)?).await?),
        "op_decide" => encode(&handle_op_decide(host, gate, decode(input)?).await?),
        "op_withdraw" => encode(&handle_op_withdraw(host, gate, decode(input)?).await?),
        "op_list" => encode(&handle_op_list(host, decode_or_default(input)?).await?),
        "op_get" => encode(&handle_op_get(host, decode(input)?).await?),
        "op_expire" => encode(&handle_op_expire(host, gate, decode_or_default(input)?).await?),
        "question_ask" => encode(&handle_question_ask(host, gate, decode(input)?).await?),
        "question_answer" => {
            encode(&question_climb::handle_question_answer(host, gate, decode(input)?).await?)
        }
        "question_list" => encode(&handle_question_list(host, decode(input)?).await?),
        "link_op" => handle_link_op(host, gate, decode(input)?).await,
        "invoke_tool" | "link_tool" | "link_tool_defs" => {
            tools::dispatch(host, gate, method, input).await
        }
        "link_question" => handle_link_question(host, gate, decode(input)?).await,
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SERVICE}.{method}"),
        )),
    }
}

fn decode_or_default<T: Default + serde::de::DeserializeOwned>(
    value: Value,
) -> Result<T, HostError> {
    if value.is_null() {
        Ok(T::default())
    } else {
        decode(value)
    }
}

fn stamp_link_payload(env: LinkEnvelope) -> Result<(String, Value), HostError> {
    let mut obj = match env.payload {
        Value::Object(map) => map,
        _ => {
            return Err(HostError::new(
                "invalid_input",
                "link payload must be a JSON object",
            ));
        }
    };
    let action = obj
        .remove("action")
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or_else(|| HostError::new("invalid_input", "action is required"))?;
    obj.insert("room_id".to_owned(), Value::String(env.room_id));
    obj.insert("actor_session".to_owned(), Value::String(env.session_id));
    Ok((action, Value::Object(obj)))
}

pub(crate) async fn handle_link_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    env: LinkEnvelope,
) -> Result<Value, HostError> {
    let (action, stamped) = stamp_link_payload(env)?;
    match action.as_str() {
        "decide" => question_climb::handle_decide(host, gate, decode(stamped)?).await,
        "answer" => {
            encode(&question_climb::handle_question_answer(host, gate, decode(stamped)?).await?)
        }
        "withdraw" => question_climb::handle_withdraw(host, gate, decode(stamped)?).await,
        "list" => encode(&handle_op_list(host, decode(stamped)?).await?),
        "ask" => encode(&handle_question_ask(host, gate, decode(stamped)?).await?),
        "get" => question_climb::handle_get(host, decode(stamped)?).await,
        "grant" => encode(&authority::handle_grant(host, gate, decode(stamped)?).await?),
        "revoke" => encode(&authority::handle_revoke(host, gate, decode(stamped)?).await?),
        "authority" => encode(&authority::handle_authority(host, decode(stamped)?).await?),
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported op action '{other}'"),
        )),
    }
}

async fn handle_link_question<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    env: LinkEnvelope,
) -> Result<Value, HostError> {
    let (action, stamped) = stamp_link_payload(env)?;
    match action.as_str() {
        "ask" => encode(&handle_question_ask(host, gate, decode(stamped)?).await?),
        "list" => encode(&handle_question_list(host, decode(stamped)?).await?),
        "answer" => {
            encode(&question_climb::handle_question_answer(host, gate, decode(stamped)?).await?)
        }
        "forward" => {
            encode(&question_climb::handle_question_forward(host, gate, decode(stamped)?).await?)
        }
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported question action '{other}'"),
        )),
    }
}

fn make_op_id(room_id: &str, num: u64) -> String {
    if room_id.is_empty() {
        format!("op__{num}")
    } else {
        format!("op_{room_id}_{num}")
    }
}

fn make_question_id(room_id: &str, num: u64) -> String {
    format!("q_{room_id}_{num}")
}

struct PreparedSubmit {
    room_id: String,
    kind: String,
    actor: Principal,
    requested_by: String,
    args_sha256: String,
    replay_key: Option<String>,
    immediate: bool,
    by_authority: bool,
}

fn prepare_submit(req: &OpSubmitReq) -> Result<PreparedSubmit, HostError> {
    let kind = req.kind.trim();
    if kind.is_empty() {
        return Err(HostError::new("invalid_input", "kind is required"));
    }
    let actor = resolve_submit_actor(req.actor.clone(), req.actor_session.as_deref())?;
    let room_id = req.room_id.trim().to_owned();
    if room_id.is_empty() && !matches!(actor, Principal::Owner) {
        return Err(HostError::new(
            "forbidden",
            "only owner may submit global operations",
        ));
    }
    let client_id = validate_client_id(req.client_id.as_deref())?;
    let plugin_id = req
        .plugin_id
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or("owner");
    let (scope_kind, scope_id) = request_scope(&actor, plugin_id);
    let replay_key = client_id.map(|cid| replay_key("op_submit", scope_kind, scope_id, &cid));
    let class = req.class.unwrap_or_default();
    Ok(PreparedSubmit {
        room_id,
        kind: kind.to_owned(),
        immediate: should_run_immediately(&actor, class),
        actor,
        requested_by: plugin_id.to_owned(),
        args_sha256: canonical_json_sha256(&req.args),
        replay_key,
        by_authority: false,
    })
}

fn build_new_operation(
    id: String,
    prep: &PreparedSubmit,
    req: &OpSubmitReq,
    now_ms: i64,
    expires_at_ms: i64,
) -> Operation {
    Operation {
        id,
        room_id: prep.room_id.clone(),
        kind: prep.kind.clone(),
        class: req.class.unwrap_or_default(),
        state: if prep.immediate {
            OpState::Approved
        } else {
            OpState::Pending
        },
        actor: prep.actor.clone(),
        requested_by: prep.requested_by.clone(),
        args: req.args.clone(),
        args_sha256: prep.args_sha256.clone(),
        summary: req.summary.clone(),
        execute_service: req.execute_service.trim().to_owned(),
        card: req.card.clone(),
        decider: None,
        decided_by: if prep.immediate {
            Some(prep.actor.clone())
        } else {
            None
        },
        decision_reason: if prep.by_authority {
            "authority".to_owned()
        } else {
            String::new()
        },
        result: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        expires_at_ms,
        chain: Vec::new(),
        replay_key: prep.replay_key.clone(),
    }
}

async fn handle_op_submit<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: OpSubmitReq,
) -> Result<OpSubmitRes, HostError> {
    let mut prep = prepare_submit(&req)?;
    if !prep.immediate && req.class == Some(OpClass::Delegated) {
        let view = load_room_view(host, &prep.room_id).await?;
        prep.by_authority = view.requester_runs(OpClass::Delegated, &prep.actor, &prep.kind);
        prep.immediate = prep.by_authority;
    }
    let now = host.now_ms();
    let expires_at_ms = compute_expires_at(now, req.expires_in_ms)?;
    let (operation, deduplicated) = {
        let _hold = gate.hold().await;
        submit_locked(host, &prep, &req, (now, expires_at_ms)).await?
    };
    if deduplicated {
        return Ok(OpSubmitRes {
            operation,
            deduplicated,
        });
    }
    finish_submit(host, gate, operation, prep.immediate).await
}

async fn submit_locked<H: Host + ?Sized>(
    host: &H,
    prep: &PreparedSubmit,
    req: &OpSubmitReq,
    times: (i64, i64),
) -> Result<(Operation, bool), HostError> {
    let (now, expires_at_ms) = times;
    let mut bucket = get_op_bucket(host, &prep.room_id).await?;
    if let Some(key) = prep.replay_key.as_deref()
        && let Some(existing) = bucket
            .ops
            .iter()
            .find(|op| op.replay_key.as_deref() == Some(key))
    {
        put_op_index(host, &existing.id, &prep.room_id).await?;
        return Ok((existing.clone(), true));
    }
    if !prep.immediate {
        let dkey = DedupKey {
            room_id: &prep.room_id,
            requested_by: &prep.requested_by,
            actor: &prep.actor,
            kind: &prep.kind,
            args_sha256: &prep.args_sha256,
        };
        if let Some(idx) = find_live_pending_dedup(&bucket.ops, &dkey, now) {
            return Ok((bucket.ops[idx].clone(), true));
        }
    }
    bucket.next_num += 1;
    let op_id = make_op_id(&prep.room_id, bucket.next_num);
    let created = build_new_operation(op_id, prep, req, now, expires_at_ms);
    bucket.ops.push(created.clone());
    put_op_bucket(host, &prep.room_id, &bucket).await?;
    put_op_index(host, &created.id, &prep.room_id).await?;
    Ok((created, false))
}

async fn finish_submit<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    mut created: Operation,
    immediate: bool,
) -> Result<OpSubmitRes, HostError> {
    if !immediate {
        created.decider = notify_new_request(host, &created).await;
        ui::emit_ui_updated(host, "op_submitted").await;
        return Ok(OpSubmitRes {
            operation: created,
            deduplicated: false,
        });
    }
    let (ran, _) = run_approved_op(host, gate, &created.room_id, &created.id).await?;
    ui::emit_ui_updated(host, "op_submitted").await;
    Ok(OpSubmitRes {
        operation: ran,
        deduplicated: false,
    })
}

pub(crate) async fn run_approved_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    room_id: &str,
    op_id: &str,
) -> Result<(Operation, bool), HostError> {
    let running =
        transition_op(host, gate, (room_id, op_id), (OpState::Running, None)).await?;
    let (final_state, result) = if running.execute_service.is_empty() {
        (
            OpState::Done,
            OpResult {
                ok: true,
                summary: "approved".to_owned(),
                cause: String::new(),
                output: Value::Null,
            },
        )
    } else {
        let exec_req = ExecuteApprovedReq {
            op_id: running.id.clone(),
            kind: running.kind.clone(),
            room_id: running.room_id.clone(),
            actor: running.actor.clone(),
            args: running.args.clone(),
            requested_by: running.requested_by.clone(),
        };
        let res = invoke_execute_approved(host, &running.execute_service, &exec_req).await;
        op_result_from_exec(res)
    };
    let (finished, committed) =
        finish_running_op(host, gate, (room_id, op_id), (final_state, result)).await?;
    if committed {
        emit_event(
            host,
            TOPIC_OP_RAN,
            json!({
                "op_id": &finished.id,
                "room_id": &finished.room_id,
                "state": finished.state,
                "result": &finished.result
            }),
        )
        .await;
    }
    Ok((finished, committed))
}

fn op_result_from_exec(outcome: Result<Value, HostError>) -> (OpState, OpResult) {
    match outcome {
        Ok(output) if output.get("ok").and_then(Value::as_bool) == Some(false) => {
            let cause = output
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("failed")
                .to_owned();
            let summary = format!("operation {cause}");
            (
                OpState::Failed,
                OpResult {
                    ok: false,
                    summary,
                    cause,
                    output,
                },
            )
        }
        Ok(output) => (
            OpState::Done,
            OpResult {
                ok: true,
                summary: "ok".to_owned(),
                cause: String::new(),
                output,
            },
        ),
        Err(err) => (
            OpState::Failed,
            OpResult {
                ok: false,
                summary: err.message,
                cause: err.code,
                output: Value::Null,
            },
        ),
    }
}

async fn transition_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    target: (&str, &str),
    next: (OpState, Option<OpResult>),
) -> Result<Operation, HostError> {
    let (room_id, op_id) = target;
    let (next_state, result) = next;
    let _hold = gate.hold().await;
    let mut bucket = get_op_bucket(host, room_id).await?;
    let Some(op) = bucket.ops.iter_mut().find(|o| o.id == op_id) else {
        return Err(HostError::new("not_found", format!("operation '{op_id}' not found")));
    };
    op.state = next_state;
    op.updated_at_ms = host.now_ms();
    if let Some(res) = result {
        op.result = Some(res);
    }
    let snapshot = op.clone();
    put_op_bucket(host, room_id, &bucket).await?;
    Ok(snapshot)
}

async fn finish_running_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    target: (&str, &str),
    next: (OpState, OpResult),
) -> Result<(Operation, bool), HostError> {
    let (room_id, op_id) = target;
    let (next_state, result) = next;
    let _hold = gate.hold().await;
    let mut bucket = get_op_bucket(host, room_id).await?;
    let Some(op) = bucket.ops.iter_mut().find(|o| o.id == op_id) else {
        return Err(HostError::new("not_found", format!("operation '{op_id}' not found")));
    };
    if op.state != OpState::Running {
        return Ok((op.clone(), false));
    }
    op.state = next_state;
    op.updated_at_ms = host.now_ms();
    op.result = Some(result);
    let snapshot = op.clone();
    put_op_bucket(host, room_id, &bucket).await?;
    Ok((snapshot, true))
}

pub(crate) async fn handle_op_withdraw<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: OpWithdrawReq,
) -> Result<OpWithdrawRes, HostError> {
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let idx = get_op_index(host, &req.id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("operation '{}' not found", req.id)))?;
    let snapshot = withdraw_op(host, gate, &idx.room_id, (&req, &actor)).await?;
    emit_event(
        host,
        TOPIC_OP_DECIDED,
        json!({
            "op_id": &snapshot.id,
            "room_id": &snapshot.room_id,
            "state": snapshot.state,
            "decided_by": &actor
        }),
    )
    .await;
    if actor != snapshot.actor {
        notify_op_outcome(host, &snapshot).await;
    }
    ui::emit_ui_updated(host, "op_withdrawn").await;
    Ok(OpWithdrawRes {
        operation: snapshot,
    })
}

async fn withdraw_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    room_id: &str,
    request: (&OpWithdrawReq, &Principal),
) -> Result<Operation, HostError> {
    let (req, actor) = request;
    let _hold = gate.hold().await;
    let mut bucket = get_op_bucket(host, room_id).await?;
    let Some(op) = bucket.ops.iter_mut().find(|o| o.id == req.id) else {
        return Err(HostError::new(
            "not_found",
            format!("operation '{}' not found", req.id),
        ));
    };
    if !can_withdraw(op, actor) {
        return Err(HostError::new("forbidden", "actor cannot withdraw this operation"));
    }
    if op.state != OpState::Pending {
        return Err(HostError::new("conflict", "operation is not pending"));
    }
    let now = host.now_ms();
    if is_expired(op, now) {
        return Err(HostError::new("conflict", "operation has expired"));
    }
    op.updated_at_ms = now;
    op.state = OpState::Withdrawn;
    op.decided_by = Some(actor.clone());
    op.decision_reason = req.reason.clone();
    let snapshot = op.clone();
    put_op_bucket(host, room_id, &bucket).await?;
    Ok(snapshot)
}

async fn handle_op_list<H: Host + ?Sized>(
    host: &H,
    req: OpListReq,
) -> Result<OpListRes, HostError> {
    let room_id = req.room_id.trim();
    let actor = resolve_action_actor(req.actor_session.as_deref());
    if room_id.is_empty() && !matches!(actor, Principal::Owner) {
        return Err(HostError::new(
            "forbidden",
            "global operations are owner-only",
        ));
    }
    let bucket = get_op_bucket(host, room_id).await?;
    let view = load_room_view(host, room_id).await?;
    let now = host.now_ms();
    let operations = bucket
        .ops
        .into_iter()
        .filter(|op| req.all || (op.state == OpState::Pending && !is_expired(op, now)))
        .map(|mut op| {
            op.decider = Some(view.derive_decider(&op));
            op
        })
        .collect();
    let questions = question_climb::waiting_on(host, room_id, &view, &actor).await?;
    Ok(OpListRes {
        operations,
        questions,
    })
}

pub(crate) async fn handle_op_get<H: Host + ?Sized>(
    host: &H,
    req: OpGetReq,
) -> Result<OpGetRes, HostError> {
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let (idx, mut op) = get_operation(host, &req.id).await?;
    if !can_view_room(&op.room_id, &actor, req.room_id.as_deref()) {
        return Err(HostError::new(
            "forbidden",
            "actor cannot view this operation",
        ));
    }
    let view = load_room_view(host, &idx.room_id).await?;
    op.decider = Some(view.derive_decider(&op));
    Ok(OpGetRes { operation: op })
}

pub(crate) async fn handle_op_expire<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: OpExpireReq,
) -> Result<OpExpireRes, HostError> {
    let now = req.now_ms.unwrap_or_else(|| host.now_ms());
    let mut expired = Vec::new();
    for (room_id, _) in list_op_buckets(host).await? {
        let _hold = gate.hold().await;
        let mut bucket = get_op_bucket(host, &room_id).await?;
        let mut ids = expire_pending_in_bucket(&mut bucket, now);
        if !ids.is_empty() {
            put_op_bucket(host, &room_id, &bucket).await?;
            for op in bucket.ops.iter().filter(|op| ids.contains(&op.id)) {
                notify_op_outcome(host, op).await;
            }
            expired.append(&mut ids);
        }
    }
    Ok(OpExpireRes { expired })
}

pub(crate) async fn recover_interrupted<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
) -> Result<Vec<String>, HostError> {
    let now = host.now_ms();
    let mut recovered = Vec::new();
    for (room_id, _) in list_op_buckets(host).await? {
        let recovered_ops = {
            let _hold = gate.hold().await;
            let mut bucket = get_op_bucket(host, &room_id).await?;
            let ops = recover_interrupted_in_bucket(&mut bucket, now);
            if !ops.is_empty() {
                put_op_bucket(host, &room_id, &bucket).await?;
            }
            ops
        };
        for op in recovered_ops {
            emit_event(
                host,
                TOPIC_OP_RAN,
                json!({
                    "op_id": &op.id,
                    "room_id": &op.room_id,
                    "state": op.state,
                    "result": &op.result
                }),
            )
            .await;
            crate::decide::notify_op_outcome(host, &op).await;
            recovered.push(op.id);
        }
    }
    Ok(recovered)
}

pub(crate) async fn reconcile_indexes<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    for (room_id, bucket) in list_op_buckets(host).await? {
        for op in &bucket.ops {
            if get_op_index(host, &op.id).await?.is_none() {
                put_op_index(host, &op.id, &room_id).await?;
            }
        }
    }
    for (room_id, questions) in list_room_questions(host).await? {
        for q in &questions.questions {
            if get_question_index(host, &q.id).await?.is_none() {
                put_question_index(host, &q.id, &room_id).await?;
            }
        }
    }
    Ok(())
}

async fn handle_question_ask<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: QuestionAskReq,
) -> Result<QuestionAskRes, HostError> {
    let session_id = req
        .actor_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostError::new("forbidden", "only sessions can ask owner questions"))?
        .to_owned();
    let room_id = req.room_id.trim().to_owned();
    if room_id.is_empty() {
        return Err(HostError::new("invalid_input", "room_id is required"));
    }
    let text = validate_question_text(&req.text, "text")?;
    let meanwhile = validate_question_text(&req.meanwhile, "meanwhile")?;
    let client_id = validate_client_id(req.client_id.as_deref())?;
    let rkey = client_id.map(|cid| replay_key("question_ask", "session", &session_id, &cid));
    let view = load_room_view(host, &room_id).await?;
    if view
        .snap
        .as_ref()
        .is_some_and(|snap| !snap.is_open(&session_id))
    {
        return Err(HostError::new("session_closed", "session is not open"));
    }
    let (question, is_new) = commit_new_question(
        host,
        gate,
        (&room_id, &session_id),
        (&text, &meanwhile, req.blocked),
        rkey.as_deref(),
    )
    .await?;
    let mut waiting_on = String::new();
    if question.state == QuestionState::Pending {
        waiting_on = if is_new {
            question_climb::announce(host, &view, &question).await?
        } else {
            question_climb::waiting_label(&view, &question)
        };
    }
    ui::emit_ui_updated(host, "question_asked").await;
    Ok(QuestionAskRes {
        question,
        waiting_on,
    })
}

fn new_question_record(
    id: String,
    ids: (&str, &str),
    body: (&str, &str, bool),
    now_ms: i64,
) -> QuestionRecord {
    QuestionRecord {
        id,
        room_id: ids.0.to_owned(),
        session_id: ids.1.to_owned(),
        text: body.0.to_owned(),
        meanwhile: body.1.to_owned(),
        blocked: body.2,
        state: QuestionState::Pending,
        answer: String::new(),
        asked_at_ms: now_ms,
        answered_at_ms: 0,
        withdrawn_at_ms: 0,
        chain: Vec::new(),
        decided_by: None,
        replay_key: None,
    }
}

async fn commit_new_question<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    ids: (&str, &str),
    body: (&str, &str, bool),
    rkey: Option<&str>,
) -> Result<(QuestionRecord, bool), HostError> {
    let room_id = ids.0;
    let _hold = gate.hold().await;
    let mut rooms = get_room_questions(host, room_id).await?;
    if let Some(key) = rkey
        && let Some(existing) = rooms
            .questions
            .iter()
            .find(|q| q.replay_key.as_deref() == Some(key))
    {
        put_question_index(host, &existing.id, room_id).await?;
        return Ok((existing.clone(), false));
    }
    rooms.next_num += 1;
    let qid = make_question_id(room_id, rooms.next_num);
    let mut record = new_question_record(qid, ids, body, host.now_ms());
    record.replay_key = rkey.map(str::to_owned);
    rooms.questions.push(record.clone());
    put_room_questions(host, room_id, &rooms).await?;
    put_question_index(host, &record.id, room_id).await?;
    Ok((record, true))
}

async fn handle_question_list<H: Host + ?Sized>(
    host: &H,
    req: QuestionListReq,
) -> Result<QuestionListRes, HostError> {
    let room_id = req.room_id.trim();
    if room_id.is_empty() {
        return Err(HostError::new("invalid_input", "room_id is required"));
    }
    let rooms = get_room_questions(host, room_id).await?;
    let questions = sort_questions_for_list(&rooms.questions);
    Ok(QuestionListRes { questions })
}

pub(crate) async fn on_event<H: Host + ?Sized>(host: &H, gate: &Gate, topic: &str, data: Value) {
    match topic {
        TOPIC_TICK => {
            let _ = handle_op_expire(host, gate, OpExpireReq::default()).await;
            schedule_tick(host).await;
        }
        TOPIC_TRANSFERRED => {
            if let Ok(event) = decode::<TransferredEvent>(data) {
                let _ = handle_transferred(host, gate, event).await;
            }
        }
        TOPIC_SESSION_CLOSED => {
            if let Ok(event) = decode::<SessionClosedEvent>(data) {
                let _ = handle_session_closed(host, gate, event).await;
            }
        }
        _ => {}
    }
}

async fn handle_transferred<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    event: TransferredEvent,
) -> Result<(), HostError> {
    for hold in &event.holds {
        if hold.kind != "question" {
            continue;
        }
        let room_id = match hold.metadata.get("room_id").and_then(Value::as_str) {
            Some(rid) if !rid.is_empty() => rid.to_owned(),
            _ => match get_question_index(host, &hold.id).await? {
                Some(idx) => idx.room_id,
                None => continue,
            },
        };
        let target = (room_id.as_str(), hold.id.as_str());
        if let Some(withdrawn) = withdraw_question_by_id(host, gate, target).await? {
            emit_event(
                host,
                TOPIC_QUESTION_WITHDRAWN,
                json!({
                    "question_id": &withdrawn.id,
                    "room_id": &withdrawn.room_id,
                    "session_id": &withdrawn.session_id
                }),
            )
            .await;
            ui::emit_ui_updated(host, "question_withdrawn").await;
        }
        let _ = resp_release_question(host, &event.to_session_id, &hold.id).await;
    }
    Ok(())
}

pub(crate) async fn withdraw_question_by_id<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    target: (&str, &str),
) -> Result<Option<QuestionRecord>, HostError> {
    let (room_id, question_id) = target;
    let _hold = gate.hold().await;
    let mut rooms = get_room_questions(host, room_id).await?;
    let Some(q) = rooms.questions.iter_mut().find(|q| q.id == question_id) else {
        return Ok(None);
    };
    if q.state != QuestionState::Pending {
        return Ok(None);
    }
    q.state = QuestionState::Withdrawn;
    q.withdrawn_at_ms = host.now_ms();
    let snapshot = q.clone();
    put_room_questions(host, room_id, &rooms).await?;
    Ok(Some(snapshot))
}

async fn handle_session_closed<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    event: SessionClosedEvent,
) -> Result<(), HostError> {
    if event.room_id.is_empty() || event.closed.is_empty() {
        return Ok(());
    }
    let closed: BTreeSet<String> = event.closed.into_iter().collect();
    let withdrawn_qs = withdraw_questions_for_sessions(host, gate, &event.room_id, &closed).await?;
    let had_changes = !withdrawn_qs.is_empty();
    for q in withdrawn_qs {
        emit_event(
            host,
            TOPIC_QUESTION_WITHDRAWN,
            json!({
                "question_id": &q.id,
                "room_id": &q.room_id,
                "session_id": &q.session_id
            }),
        )
        .await;
    }
    let withdrawn_ops = withdraw_ops_for_sessions(host, gate, &event.room_id, &closed).await?;
    let had_changes = had_changes || !withdrawn_ops.is_empty();
    for op_id in withdrawn_ops {
        emit_event(
            host,
            TOPIC_OP_DECIDED,
            json!({
                "op_id": op_id,
                "room_id": &event.room_id,
                "state": OpState::Withdrawn,
                "reason": "session_closed"
            }),
        )
        .await;
    }
    notify_decider_changes(host, &event.room_id, &closed).await;
    if had_changes {
        ui::emit_ui_updated(host, "session_closed").await;
    }
    Ok(())
}

async fn withdraw_questions_for_sessions<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    room_id: &str,
    closed: &BTreeSet<String>,
) -> Result<Vec<QuestionRecord>, HostError> {
    let _hold = gate.hold().await;
    let mut rooms = get_room_questions(host, room_id).await?;
    let now = host.now_ms();
    let mut withdrawn = Vec::new();
    for q in &mut rooms.questions {
        if q.state == QuestionState::Pending && closed.contains(&q.session_id) {
            q.state = QuestionState::Withdrawn;
            q.withdrawn_at_ms = now;
            withdrawn.push(q.clone());
        }
    }
    if !withdrawn.is_empty() {
        put_room_questions(host, room_id, &rooms).await?;
    }
    Ok(withdrawn)
}

async fn withdraw_ops_for_sessions<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    room_id: &str,
    closed: &BTreeSet<String>,
) -> Result<Vec<String>, HostError> {
    let _hold = gate.hold().await;
    let mut bucket = get_op_bucket(host, room_id).await?;
    let now = host.now_ms();
    let mut withdrawn = Vec::new();
    for op in &mut bucket.ops {
        if op_targets_closed_session(op, closed) {
            op.state = OpState::Withdrawn;
            op.updated_at_ms = now;
            op.decision_reason = "session_closed".to_owned();
            withdrawn.push(op.id.clone());
        }
    }
    if !withdrawn.is_empty() {
        put_op_bucket(host, room_id, &bucket).await?;
    }
    Ok(withdrawn)
}
