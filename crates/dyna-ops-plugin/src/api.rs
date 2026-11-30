use std::collections::BTreeSet;

use dyna_caller::CallerPolicy;
use dyna_room::types::Principal;
use serde_json::{Value, json};

use crate::domain::{
    DedupKey, RoomTreeSnapshot, caller_scope, can_decide, can_view_op, can_withdraw,
    canonical_json_sha256, compute_expires_at, expire_pending_in_bucket, find_live_pending_dedup,
    is_expired, op_targets_closed_session, recover_interrupted_in_bucket, resolve_action_actor,
    resolve_decider, resolve_submit_actor, should_run_immediately, sort_questions_for_list,
    truncate_label, validate_client_id, validate_question_text,
};
use crate::host::{Host, HostError, decode, encode};
use crate::integrations::{
    emit_event, invoke_execute_approved, load_room_tree, post_notice, register_link_allowlist,
    resp_hold_question, resp_release_question, schedule_tick,
};
use crate::manifest::{
    ID, SERVICE, TOPIC_LINK_READY, TOPIC_OP_DECIDED, TOPIC_OP_RAN, TOPIC_QUESTION_ANSWERED,
    TOPIC_QUESTION_WITHDRAWN, TOPIC_SESSION_CLOSED, TOPIC_TICK, TOPIC_TRANSFERRED,
};
use crate::models::{
    AskOwnerGrantReq, AskOwnerGrantRes, ExecuteApprovedReq, HOLD_LABEL_LIMIT, LinkEnvelope,
    OpDecideReq, OpDecideRes, OpExpireReq, OpExpireRes, OpGetReq, OpGetRes, OpIndexEntry,
    OpListReq, OpListRes, OpResult, OpState, OpSubmitReq, OpSubmitRes, OpWithdrawReq,
    OpWithdrawRes, Operation, QuestionAnswerReq, QuestionAnswerRes, QuestionAskReq,
    QuestionAskRes, QuestionIndexEntry, QuestionListReq, QuestionListRes, QuestionRecord,
    QuestionState, ReplayRecord, SessionClosedEvent, TransferredEvent,
};
use crate::store::{
    MAX_CAS_ATTEMPTS, NS_GRANTS, NS_OP_INDEX, NS_QUESTION_INDEX, NS_REPLAYS, NS_ROOM_QUESTIONS,
    bucket_location, cas_exhausted, commit_batch, get_grants, get_op_bucket, get_op_index,
    get_op_rooms, get_question_index, get_replay, get_room_questions, grants_key, is_cas_conflict,
    op_index_key, op_rooms_key, put_op, question_index_key, replay_key, room_questions_key,
};
use crate::ui;

pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

const OWNER_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.ops"];
const DECIDE_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.rooms", "dyna.ops"];
const READ_CALLERS: &[&str] = &[
    "dyna.owner",
    "dyna.ui",
    "dyna.rooms",
    "dyna.context",
    "dyna.ops",
];

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_any("op_submit")
        .allow_methods(&["op_decide", "op_withdraw"], DECIDE_CALLERS)
        .allow_methods(&["op_list", "op_get", "question_list"], READ_CALLERS)
        .allow_methods(
            &[
                "op_expire",
                "question_answer",
                "grant_ask_owner",
                "revoke_ask_owner",
            ],
            OWNER_CALLERS,
        )
        .allow("question_ask", &["dyna.rooms", "dyna.ops"])
        .allow("render_ui", &["nacho.ui-registry", ID])
        .allow("ui_action", &["nacho.ui-registry"])
        .allow_methods(&["link_op", "link_question"], &["dyna.link"])
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    caller_policy()
        .check(meta.caller, meta.method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    if meta.method == "render_ui" {
        return encode(&ui::render_ui(host, decode(input)?).await?);
    }
    if meta.method == "ui_action" {
        return encode(&ui::handle_action(host, decode(input)?).await);
    }
    let caller = meta.caller.unwrap_or_default();
    dispatch_method(host, caller, meta.method, input).await
}

async fn dispatch_method<H: Host + ?Sized>(
    host: &H,
    caller: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "op_submit" => encode(&handle_op_submit(host, caller, decode(input)?).await?),
        "op_decide" => encode(&handle_op_decide(host, caller, decode(input)?).await?),
        "op_withdraw" => encode(&handle_op_withdraw(host, caller, decode(input)?).await?),
        "op_list" => encode(&handle_op_list(host, caller, decode_or_default(input)?).await?),
        "op_get" => encode(&handle_op_get(host, caller, decode(input)?).await?),
        "op_expire" => encode(&handle_op_expire(host, decode_or_default(input)?).await?),
        "question_ask" => encode(&handle_question_ask(host, decode(input)?).await?),
        "question_answer" => encode(&handle_question_answer(host, decode(input)?).await?),
        "question_list" => encode(&handle_question_list(host, decode(input)?).await?),
        "grant_ask_owner" => encode(&handle_grant_ask_owner(host, decode(input)?, true).await?),
        "revoke_ask_owner" => encode(&handle_grant_ask_owner(host, decode(input)?, false).await?),
        "link_op" => handle_link_op(host, decode(input)?).await,
        "link_question" => handle_link_question(host, decode(input)?).await,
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

async fn handle_link_op<H: Host + ?Sized>(
    host: &H,
    env: LinkEnvelope,
) -> Result<Value, HostError> {
    let (action, stamped) = stamp_link_payload(env)?;
    match action.as_str() {
        "decide" => encode(&handle_op_decide(host, "dyna.rooms", decode(stamped)?).await?),
        "withdraw" => encode(&handle_op_withdraw(host, "dyna.rooms", decode(stamped)?).await?),
        "list" => encode(&handle_op_list(host, "dyna.rooms", decode(stamped)?).await?),
        "get" => encode(&handle_op_get(host, "dyna.rooms", decode(stamped)?).await?),
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported op action '{other}'"),
        )),
    }
}

async fn handle_link_question<H: Host + ?Sized>(
    host: &H,
    env: LinkEnvelope,
) -> Result<Value, HostError> {
    let (action, stamped) = stamp_link_payload(env)?;
    match action.as_str() {
        "ask" => encode(&handle_question_ask(host, decode(stamped)?).await?),
        "list" => encode(&handle_question_list(host, decode(stamped)?).await?),
        "answer" => Err(HostError::new(
            "forbidden",
            "sessions cannot answer owner questions",
        )),
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported question action '{other}'"),
        )),
    }
}

fn make_op_id(room_id: &str, num: u64) -> String {
    if room_id.is_empty() {
        format!("op_global_{num}")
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
    replay_storage_key: Option<String>,
    immediate: bool,
}

fn prepare_submit(caller: &str, req: &OpSubmitReq) -> Result<PreparedSubmit, HostError> {
    let kind = req.kind.trim();
    if kind.is_empty() {
        return Err(HostError::new("invalid_input", "kind is required"));
    }
    let actor = resolve_submit_actor(caller, req.actor.clone(), req.actor_session.as_deref())?;
    let room_id = req.room_id.trim().to_owned();
    if room_id.is_empty() && !matches!(actor, Principal::Owner) {
        return Err(HostError::new(
            "forbidden",
            "only owner may submit global operations",
        ));
    }
    let client_id = validate_client_id(req.client_id.as_deref())?;
    let (scope_kind, scope_id) = caller_scope(&actor, caller);
    let replay_storage_key = client_id.map(|cid| replay_key("op_submit", scope_kind, scope_id, &cid));
    let class = req.class.unwrap_or_default();
    Ok(PreparedSubmit {
        room_id,
        kind: kind.to_owned(),
        immediate: should_run_immediately(&actor, class),
        actor,
        requested_by: caller.to_owned(),
        args_sha256: canonical_json_sha256(&req.args),
        replay_storage_key,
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
        decision_reason: String::new(),
        result: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        expires_at_ms,
        root_approves: req.root_approves,
    }
}

async fn find_replayed_op<H: Host + ?Sized>(
    host: &H,
    rkey: &str,
) -> Result<Option<Operation>, HostError> {
    let Some(replay) = get_replay(host, rkey).await? else {
        return Ok(None);
    };
    let Some(idx) = get_op_index(host, &replay.id).await? else {
        return Ok(None);
    };
    let bucket = get_op_bucket(host, &idx.room_id).await?;
    Ok(bucket.value.ops.into_iter().find(|op| op.id == replay.id))
}

async fn try_dedup_pending<H: Host + ?Sized>(
    host: &H,
    prep: &PreparedSubmit,
    bucket_v: &crate::store::Versioned<crate::models::OpBucket>,
    now: i64,
    expired_any: bool,
) -> Option<Operation> {
    if prep.immediate {
        return None;
    }
    let dkey = DedupKey {
        room_id: &prep.room_id,
        requested_by: &prep.requested_by,
        actor: &prep.actor,
        kind: &prep.kind,
        args_sha256: &prep.args_sha256,
    };
    let idx = find_live_pending_dedup(&bucket_v.value.ops, &dkey, now)?;
    let dup = bucket_v.value.ops[idx].clone();
    if expired_any {
        let (ns, bkey) = bucket_location(&prep.room_id);
        if let Ok(op) = put_op(ns, bkey, &bucket_v.value, Some(bucket_v.version)) {
            let _ = commit_batch(host, vec![op]).await;
        }
    }
    Some(dup)
}

async fn handle_op_submit<H: Host + ?Sized>(
    host: &H,
    caller: &str,
    req: OpSubmitReq,
) -> Result<OpSubmitRes, HostError> {
    let prep = prepare_submit(caller, &req)?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        if let Some(ref rkey) = prep.replay_storage_key
            && let Some(existing) = find_replayed_op(host, rkey).await?
        {
            return Ok(OpSubmitRes {
                operation: existing,
                deduplicated: true,
            });
        }
        let now = host.now_ms();
        let expires_at_ms = compute_expires_at(now, req.expires_in_ms)?;
        let mut bucket_v = get_op_bucket(host, &prep.room_id).await?;
        let expired_any = !expire_pending_in_bucket(&mut bucket_v.value, now).is_empty();
        if let Some(dup) = try_dedup_pending(host, &prep, &bucket_v, now, expired_any).await {
            return Ok(OpSubmitRes {
                operation: dup,
                deduplicated: true,
            });
        }
        match commit_new_op(host, &prep, &req, &mut bucket_v, (now, expires_at_ms)).await {
            Ok(created) => return finish_submit(host, created, prep.immediate).await,
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("op_submit"))
}

async fn commit_new_op<H: Host + ?Sized>(
    host: &H,
    prep: &PreparedSubmit,
    req: &OpSubmitReq,
    bucket_v: &mut crate::store::Versioned<crate::models::OpBucket>,
    times: (i64, i64),
) -> Result<Operation, HostError> {
    let (ns, bkey) = bucket_location(&prep.room_id);
    bucket_v.value.next_num += 1;
    let op_id = make_op_id(&prep.room_id, bucket_v.value.next_num);
    let created = build_new_operation(op_id.clone(), prep, req, times.0, times.1);
    bucket_v.value.ops.push(created.clone());
    let mut ops = vec![
        put_op(ns, bkey, &bucket_v.value, Some(bucket_v.version))?,
        put_op(
            NS_OP_INDEX,
            op_index_key(&op_id),
            &OpIndexEntry {
                room_id: prep.room_id.clone(),
            },
            Some(0),
        )?,
    ];
    if !prep.room_id.is_empty() {
        let mut rooms_v = get_op_rooms(host).await?;
        if !rooms_v.value.rooms.contains(&prep.room_id) {
            rooms_v.value.rooms.push(prep.room_id.clone());
            ops.push(put_op(
                NS_OP_INDEX,
                op_rooms_key(),
                &rooms_v.value,
                Some(rooms_v.version),
            )?);
        }
    }
    if let Some(ref rkey) = prep.replay_storage_key {
        ops.push(put_op(
            NS_REPLAYS,
            rkey.clone(),
            &ReplayRecord { id: op_id },
            Some(0),
        )?);
    }
    commit_batch(host, ops).await?;
    Ok(created)
}

async fn finish_submit<H: Host + ?Sized>(
    host: &H,
    created: Operation,
    immediate: bool,
) -> Result<OpSubmitRes, HostError> {
    if !immediate {
        ui::emit_ui_updated(host, "op_submitted").await;
        return Ok(OpSubmitRes {
            operation: created,
            deduplicated: false,
        });
    }
    let ran = run_approved_op(host, &created.room_id, &created.id).await?;
    ui::emit_ui_updated(host, "op_submitted").await;
    Ok(OpSubmitRes {
        operation: ran,
        deduplicated: false,
    })
}

pub(crate) async fn handle_op_decide<H: Host + ?Sized>(
    host: &H,
    caller: &str,
    req: OpDecideReq,
) -> Result<OpDecideRes, HostError> {
    let actor = resolve_action_actor(caller, req.actor_session.as_deref())?;
    let idx = get_op_index(host, &req.id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("operation '{}' not found", req.id)))?;
    let tree = load_room_tree(host, &idx.room_id).await?;
    let decided = cas_decide_op(host, &idx.room_id, &req, &actor, tree.as_ref()).await?;
    emit_event(
        host,
        TOPIC_OP_DECIDED,
        json!({
            "op_id": &decided.id,
            "room_id": &decided.room_id,
            "state": decided.state,
            "approve": req.approve,
            "decided_by": &actor,
            "reason": &decided.decision_reason
        }),
    )
    .await;
    if req.approve {
        let ran = run_approved_op(host, &idx.room_id, &req.id).await?;
        notify_op_outcome(host, &ran).await;
        ui::emit_ui_updated(host, "op_decided").await;
        return Ok(OpDecideRes { operation: ran });
    }
    notify_op_outcome(host, &decided).await;
    ui::emit_ui_updated(host, "op_decided").await;
    Ok(OpDecideRes { operation: decided })
}

async fn cas_decide_op<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    req: &OpDecideReq,
    actor: &Principal,
    tree: Option<&RoomTreeSnapshot>,
) -> Result<Operation, HostError> {
    let (ns, bkey) = bucket_location(room_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut bucket_v = get_op_bucket(host, room_id).await?;
        let Some(op) = bucket_v.value.ops.iter_mut().find(|o| o.id == req.id) else {
            return Err(HostError::new(
                "not_found",
                format!("operation '{}' not found", req.id),
            ));
        };
        if !can_decide(op, actor, tree) {
            return Err(HostError::new("forbidden", "actor cannot decide this operation"));
        }
        if op.state != OpState::Pending {
            return Err(HostError::new("conflict", "operation is not pending"));
        }
        let now = host.now_ms();
        let expired = is_expired(op, now);
        op.updated_at_ms = now;
        if expired {
            op.state = OpState::Expired;
        } else {
            op.state = if req.approve {
                OpState::Approved
            } else {
                OpState::Denied
            };
            op.decided_by = Some(actor.clone());
            op.decision_reason = req.reason.clone();
        }
        let snapshot = op.clone();
        let batch = vec![put_op(ns, bkey.clone(), &bucket_v.value, Some(bucket_v.version))?];
        match commit_batch(host, batch).await {
            Ok(_) if expired => {
                return Err(HostError::new("conflict", "operation has expired"));
            }
            Ok(_) => return Ok(snapshot),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("op_decide"))
}

async fn run_approved_op<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    op_id: &str,
) -> Result<Operation, HostError> {
    let running = cas_transition_op(host, room_id, op_id, OpState::Running, None).await?;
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
        match invoke_execute_approved(host, &running.execute_service, &exec_req).await {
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
    };
    let finished = cas_transition_op(host, room_id, op_id, final_state, Some(result)).await?;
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
    Ok(finished)
}

async fn cas_transition_op<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    op_id: &str,
    next_state: OpState,
    result: Option<OpResult>,
) -> Result<Operation, HostError> {
    let (ns, bkey) = bucket_location(room_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut bucket_v = get_op_bucket(host, room_id).await?;
        let Some(op) = bucket_v.value.ops.iter_mut().find(|o| o.id == op_id) else {
            return Err(HostError::new("not_found", format!("operation '{op_id}' not found")));
        };
        op.state = next_state;
        op.updated_at_ms = host.now_ms();
        if let Some(ref res) = result {
            op.result = Some(res.clone());
        }
        let snapshot = op.clone();
        let batch = vec![put_op(ns, bkey.clone(), &bucket_v.value, Some(bucket_v.version))?];
        match commit_batch(host, batch).await {
            Ok(_) => return Ok(snapshot),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("op_transition"))
}

async fn notify_op_outcome<H: Host + ?Sized>(host: &H, op: &Operation) {
    let Some(target) = op.actor.session_id() else {
        return;
    };
    let text = match op.state {
        OpState::Done => format!("Operation {} ({}) approved and completed.", op.id, op.kind),
        OpState::Failed => {
            let reason = op
                .result
                .as_ref()
                .map(|r| r.summary.as_str())
                .unwrap_or("execution failed");
            format!("Operation {} ({}) approved but failed: {reason}", op.id, op.kind)
        }
        OpState::Denied => format!("Operation {} ({}) denied.", op.id, op.kind),
        OpState::Withdrawn => format!("Operation {} ({}) withdrawn.", op.id, op.kind),
        _ => return,
    };
    post_notice(host, &op.room_id, Some(target), &text).await;
}

pub(crate) async fn handle_op_withdraw<H: Host + ?Sized>(
    host: &H,
    caller: &str,
    req: OpWithdrawReq,
) -> Result<OpWithdrawRes, HostError> {
    let actor = resolve_action_actor(caller, req.actor_session.as_deref())?;
    let idx = get_op_index(host, &req.id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("operation '{}' not found", req.id)))?;
    let snapshot = cas_withdraw_op(host, &idx.room_id, &req, &actor).await?;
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

async fn cas_withdraw_op<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    req: &OpWithdrawReq,
    actor: &Principal,
) -> Result<Operation, HostError> {
    let (ns, bkey) = bucket_location(room_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut bucket_v = get_op_bucket(host, room_id).await?;
        let Some(op) = bucket_v.value.ops.iter_mut().find(|o| o.id == req.id) else {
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
        let expired = is_expired(op, now);
        op.updated_at_ms = now;
        if expired {
            op.state = OpState::Expired;
        } else {
            op.state = OpState::Withdrawn;
            op.decided_by = Some(actor.clone());
            op.decision_reason = req.reason.clone();
        }
        let snapshot = op.clone();
        let batch = vec![put_op(ns, bkey.clone(), &bucket_v.value, Some(bucket_v.version))?];
        match commit_batch(host, batch).await {
            Ok(_) if expired => return Err(HostError::new("conflict", "operation has expired")),
            Ok(_) => return Ok(snapshot),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("op_withdraw"))
}

async fn handle_op_list<H: Host + ?Sized>(
    host: &H,
    caller: &str,
    req: OpListReq,
) -> Result<OpListRes, HostError> {
    let room_id = req.room_id.trim();
    if room_id.is_empty() {
        let actor = resolve_action_actor(caller, req.actor_session.as_deref())?;
        if !matches!(actor, Principal::Owner) {
            return Err(HostError::new("forbidden", "global operations are owner-only"));
        }
    }
    let bucket_v = get_op_bucket(host, room_id).await?;
    let tree = load_room_tree(host, room_id).await?;
    let now = host.now_ms();
    let operations = bucket_v
        .value
        .ops
        .into_iter()
        .filter(|op| req.all || (op.state == OpState::Pending && !is_expired(op, now)))
        .map(|mut op| {
            op.decider = Some(resolve_decider(&op, tree.as_ref()));
            op
        })
        .collect();
    Ok(OpListRes { operations })
}

async fn handle_op_get<H: Host + ?Sized>(
    host: &H,
    caller: &str,
    req: OpGetReq,
) -> Result<OpGetRes, HostError> {
    let actor = resolve_action_actor(caller, req.actor_session.as_deref())?;
    let idx = get_op_index(host, &req.id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("operation '{}' not found", req.id)))?;
    let bucket_v = get_op_bucket(host, &idx.room_id).await?;
    let mut op = bucket_v
        .value
        .ops
        .into_iter()
        .find(|o| o.id == req.id)
        .ok_or_else(|| HostError::new("not_found", format!("operation '{}' not found", req.id)))?;
    if !can_view_op(&op, &actor, req.room_id.as_deref()) {
        return Err(HostError::new("forbidden", "actor cannot view this operation"));
    }
    let tree = load_room_tree(host, &idx.room_id).await?;
    op.decider = Some(resolve_decider(&op, tree.as_ref()));
    Ok(OpGetRes { operation: op })
}

pub(crate) async fn handle_op_expire<H: Host + ?Sized>(
    host: &H,
    req: OpExpireReq,
) -> Result<OpExpireRes, HostError> {
    let now = req.now_ms.unwrap_or_else(|| host.now_ms());
    let mut rooms = get_op_rooms(host).await?.value.rooms;
    rooms.push(String::new());
    let mut expired = Vec::new();
    for room_id in rooms {
        let mut ids = expire_bucket(host, &room_id, now).await?;
        expired.append(&mut ids);
    }
    Ok(OpExpireRes { expired })
}

async fn expire_bucket<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    now_ms: i64,
) -> Result<Vec<String>, HostError> {
    let (ns, bkey) = bucket_location(room_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut bucket_v = get_op_bucket(host, room_id).await?;
        let ids = expire_pending_in_bucket(&mut bucket_v.value, now_ms);
        if ids.is_empty() {
            return Ok(ids);
        }
        let batch = vec![put_op(ns, bkey.clone(), &bucket_v.value, Some(bucket_v.version))?];
        match commit_batch(host, batch).await {
            Ok(_) => return Ok(ids),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("op_expire"))
}

pub(crate) async fn recover_interrupted<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<String>, HostError> {
    let now = host.now_ms();
    let mut rooms = get_op_rooms(host).await?.value.rooms;
    rooms.push(String::new());
    let mut recovered = Vec::new();
    for room_id in rooms {
        let mut ids = recover_bucket(host, &room_id, now).await?;
        recovered.append(&mut ids);
    }
    Ok(recovered)
}

async fn recover_bucket<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    now_ms: i64,
) -> Result<Vec<String>, HostError> {
    let (ns, bkey) = bucket_location(room_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut bucket_v = get_op_bucket(host, room_id).await?;
        let ids = recover_interrupted_in_bucket(&mut bucket_v.value, now_ms);
        if ids.is_empty() {
            return Ok(ids);
        }
        let batch = vec![put_op(ns, bkey.clone(), &bucket_v.value, Some(bucket_v.version))?];
        match commit_batch(host, batch).await {
            Ok(_) => return Ok(ids),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("recover_interrupted"))
}

async fn verify_ask_permission<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let tree = load_room_tree(host, room_id).await?;
    if let Some(ref snap) = tree {
        if !snap.is_open(session_id) {
            return Err(HostError::new("session_closed", "session is not open"));
        }
        if snap.is_root(session_id) {
            return Ok(());
        }
    }
    let grants = get_grants(host, room_id).await?;
    if grants.value.ask_owner.contains(session_id) {
        return Ok(());
    }
    Err(HostError::new(
        "no_grant",
        "session does not hold ask_owner grant",
    ))
}

async fn handle_question_ask<H: Host + ?Sized>(
    host: &H,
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
    verify_ask_permission(host, &room_id, &session_id).await?;
    let question = commit_new_question(
        host,
        (&room_id, &session_id),
        (&text, &meanwhile, req.blocked),
        rkey.as_deref(),
    )
    .await?;
    if question.state == QuestionState::Pending {
        let label = truncate_label(&question.text, HOLD_LABEL_LIMIT);
        resp_hold_question(host, &session_id, &room_id, &question.id, &label).await?;
    }
    ui::emit_ui_updated(host, "question_asked").await;
    Ok(QuestionAskRes { question })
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
    }
}

async fn commit_new_question<H: Host + ?Sized>(
    host: &H,
    ids: (&str, &str),
    body: (&str, &str, bool),
    rkey: Option<&str>,
) -> Result<QuestionRecord, HostError> {
    let room_id = ids.0;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut rq_v = get_room_questions(host, room_id).await?;
        if let Some(key) = rkey
            && let Some(replay) = get_replay(host, key).await?
            && let Some(existing) = rq_v.value.questions.iter().find(|q| q.id == replay.id)
        {
            return Ok(existing.clone());
        }
        rq_v.value.next_num += 1;
        let qid = make_question_id(room_id, rq_v.value.next_num);
        let record = new_question_record(qid.clone(), ids, body, host.now_ms());
        rq_v.value.questions.push(record.clone());
        let mut ops = vec![
            put_op(
                NS_ROOM_QUESTIONS,
                room_questions_key(room_id),
                &rq_v.value,
                Some(rq_v.version),
            )?,
            put_op(
                NS_QUESTION_INDEX,
                question_index_key(&qid),
                &QuestionIndexEntry {
                    room_id: room_id.to_owned(),
                },
                Some(0),
            )?,
        ];
        if let Some(key) = rkey {
            ops.push(put_op(
                NS_REPLAYS,
                key.to_owned(),
                &ReplayRecord { id: qid },
                Some(0),
            )?);
        }
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(record),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("question_ask"))
}

pub(crate) async fn handle_question_answer<H: Host + ?Sized>(
    host: &H,
    req: QuestionAnswerReq,
) -> Result<QuestionAnswerRes, HostError> {
    let text = validate_question_text(&req.text, "text")?;
    let idx = get_question_index(host, &req.id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("question '{}' not found", req.id)))?;
    let answered = cas_answer_question(host, &idx.room_id, &req.id, &text).await?;
    emit_event(
        host,
        TOPIC_QUESTION_ANSWERED,
        json!({
            "question_id": &answered.id,
            "room_id": &answered.room_id,
            "session_id": &answered.session_id,
            "answer": &answered.answer
        }),
    )
    .await;
    resp_release_question(host, &answered.session_id, &answered.id).await?;
    let notice = format!("Owner answered question {}: {}", answered.id, answered.answer);
    post_notice(host, &answered.room_id, Some(&answered.session_id), &notice).await;
    ui::emit_ui_updated(host, "question_answered").await;
    Ok(QuestionAnswerRes { question: answered })
}

async fn cas_answer_question<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    question_id: &str,
    text: &str,
) -> Result<QuestionRecord, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut rq_v = get_room_questions(host, room_id).await?;
        let Some(q) = rq_v.value.questions.iter_mut().find(|q| q.id == question_id) else {
            return Err(HostError::new(
                "not_found",
                format!("question '{question_id}' not found"),
            ));
        };
        if q.state != QuestionState::Pending {
            return Err(HostError::new("conflict", "question is not pending"));
        }
        q.state = QuestionState::Answered;
        q.answer = text.to_owned();
        q.answered_at_ms = host.now_ms();
        let snapshot = q.clone();
        let op = put_op(
            NS_ROOM_QUESTIONS,
            room_questions_key(room_id),
            &rq_v.value,
            Some(rq_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(snapshot),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("question_answer"))
}

async fn handle_question_list<H: Host + ?Sized>(
    host: &H,
    req: QuestionListReq,
) -> Result<QuestionListRes, HostError> {
    let room_id = req.room_id.trim();
    if room_id.is_empty() {
        return Err(HostError::new("invalid_input", "room_id is required"));
    }
    let rq_v = get_room_questions(host, room_id).await?;
    let questions = sort_questions_for_list(&rq_v.value.questions);
    Ok(QuestionListRes { questions })
}

async fn handle_grant_ask_owner<H: Host + ?Sized>(
    host: &H,
    req: AskOwnerGrantReq,
    grant: bool,
) -> Result<AskOwnerGrantRes, HostError> {
    let room_id = req.room_id.trim();
    let session_id = req.session_id.trim();
    if room_id.is_empty() || session_id.is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "room_id and session_id are required",
        ));
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut grants_v = get_grants(host, room_id).await?;
        if grant {
            grants_v.value.ask_owner.insert(session_id.to_owned());
        } else {
            grants_v.value.ask_owner.remove(session_id);
        }
        let op = put_op(
            NS_GRANTS,
            grants_key(room_id),
            &grants_v.value,
            Some(grants_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => {
                return Ok(AskOwnerGrantRes {
                    room_id: room_id.to_owned(),
                    session_id: session_id.to_owned(),
                    granted: grant,
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("ask_owner_grant"))
}

pub(crate) async fn on_event<H: Host + ?Sized>(host: &H, topic: &str, data: Value) {
    match topic {
        TOPIC_LINK_READY => register_link_allowlist(host).await,
        TOPIC_TICK => {
            let _ = handle_op_expire(host, OpExpireReq::default()).await;
            schedule_tick(host).await;
        }
        TOPIC_TRANSFERRED => {
            if let Ok(event) = decode::<TransferredEvent>(data) {
                let _ = handle_transferred(host, event).await;
            }
        }
        TOPIC_SESSION_CLOSED => {
            if let Ok(event) = decode::<SessionClosedEvent>(data) {
                let _ = handle_session_closed(host, event).await;
            }
        }
        _ => {}
    }
}

async fn handle_transferred<H: Host + ?Sized>(
    host: &H,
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
        if let Some(withdrawn) = withdraw_question_by_id(host, &room_id, &hold.id).await? {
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

async fn withdraw_question_by_id<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    question_id: &str,
) -> Result<Option<QuestionRecord>, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut rq_v = get_room_questions(host, room_id).await?;
        let Some(q) = rq_v.value.questions.iter_mut().find(|q| q.id == question_id) else {
            return Ok(None);
        };
        if q.state != QuestionState::Pending {
            return Ok(None);
        }
        q.state = QuestionState::Withdrawn;
        q.withdrawn_at_ms = host.now_ms();
        let snapshot = q.clone();
        let op = put_op(
            NS_ROOM_QUESTIONS,
            room_questions_key(room_id),
            &rq_v.value,
            Some(rq_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(Some(snapshot)),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("withdraw_question"))
}

async fn handle_session_closed<H: Host + ?Sized>(
    host: &H,
    event: SessionClosedEvent,
) -> Result<(), HostError> {
    if event.room_id.is_empty() || event.closed.is_empty() {
        return Ok(());
    }
    let closed: BTreeSet<String> = event.closed.into_iter().collect();
    let withdrawn_qs = withdraw_questions_for_sessions(host, &event.room_id, &closed).await?;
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
    let withdrawn_ops = withdraw_hostexec_ops_for_sessions(host, &event.room_id, &closed).await?;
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
    if had_changes {
        ui::emit_ui_updated(host, "session_closed").await;
    }
    Ok(())
}

async fn withdraw_questions_for_sessions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    closed: &BTreeSet<String>,
) -> Result<Vec<QuestionRecord>, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut rq_v = get_room_questions(host, room_id).await?;
        let now = host.now_ms();
        let mut withdrawn = Vec::new();
        for q in &mut rq_v.value.questions {
            if q.state == QuestionState::Pending && closed.contains(&q.session_id) {
                q.state = QuestionState::Withdrawn;
                q.withdrawn_at_ms = now;
                withdrawn.push(q.clone());
            }
        }
        if withdrawn.is_empty() {
            return Ok(withdrawn);
        }
        let op = put_op(
            NS_ROOM_QUESTIONS,
            room_questions_key(room_id),
            &rq_v.value,
            Some(rq_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(withdrawn),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("withdraw_closed_questions"))
}

async fn withdraw_hostexec_ops_for_sessions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    closed: &BTreeSet<String>,
) -> Result<Vec<String>, HostError> {
    let (ns, bkey) = bucket_location(room_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut bucket_v = get_op_bucket(host, room_id).await?;
        let now = host.now_ms();
        let mut withdrawn = Vec::new();
        for op in &mut bucket_v.value.ops {
            if op_targets_closed_session(op, closed) {
                op.state = OpState::Withdrawn;
                op.updated_at_ms = now;
                op.decision_reason = "session_closed".to_owned();
                withdrawn.push(op.id.clone());
            }
        }
        if withdrawn.is_empty() {
            return Ok(withdrawn);
        }
        let batch = vec![put_op(ns, bkey.clone(), &bucket_v.value, Some(bucket_v.version))?];
        match commit_batch(host, batch).await {
            Ok(_) => return Ok(withdrawn),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("withdraw_closed_ops"))
}
