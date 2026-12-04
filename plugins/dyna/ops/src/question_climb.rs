use std::collections::BTreeSet;

use dyna_room::types::Principal;
use serde_json::{Value, json};

use crate::api::{handle_op_get, handle_op_withdraw, withdraw_question_by_id};
use crate::authority::{RoomView, load_room_view};
use crate::decide::{check_forward, describe, handle_op_decide, name, notify_decider};
use crate::domain::{can_view_room, resolve_action_actor, truncate_label, validate_question_text};
use crate::host::{Gate, Host, HostError, encode};
use crate::integrations::{
    emit_event, post_immediate_notice, post_notice, resp_hold_question, resp_release_question,
};
use crate::manifest::{TOPIC_QUESTION_ANSWERED, TOPIC_QUESTION_WITHDRAWN};
use crate::models::{
    ChainEntry, Decision, HOLD_LABEL_LIMIT, OpDecideReq, OpGetReq, OpWithdrawReq,
    QuestionAnswerReq, QuestionAnswerRes, QuestionAskRes, QuestionForwardReq, QuestionRecord,
    QuestionState, RoomQuestions,
};
use crate::store::{get_question_index, get_room_questions, put_room_questions};
use crate::ui;

pub(crate) const QUESTION_PREFIX: &str = "q_";

fn hold_label(question: &QuestionRecord, waiting_on: &str) -> String {
    truncate_label(
        &format!("Waiting on {waiting_on}: {}", question.text),
        HOLD_LABEL_LIMIT,
    )
}

fn asks(view: &RoomView, question: &QuestionRecord) -> String {
    format!(
        "{} asks: {}; answer with op answer, or pass it up with op decide forward (question {})",
        name(view.snap.as_ref(), &question.session_id),
        question.text,
        question.id
    )
}

pub(crate) fn waiting_label(view: &RoomView, question: &QuestionRecord) -> String {
    describe(view.snap.as_ref(), &view.derive_decider(question))
}

pub(crate) async fn announce<H: Host + ?Sized>(
    host: &H,
    view: &RoomView,
    question: &QuestionRecord,
) -> Result<String, HostError> {
    let decider = view.derive_decider(question);
    let waiting_on = waiting_label(view, question);
    let label = hold_label(question, &waiting_on);
    resp_hold_question(
        host,
        &question.session_id,
        &question.room_id,
        &question.id,
        &label,
    )
    .await?;
    let head = asks(view, question);
    notify_decider(host, view.snap.as_ref(), (question, head), &decider).await;
    Ok(waiting_on)
}

pub(crate) async fn notify_decider_changes<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    view: &RoomView,
    closed: &BTreeSet<String>,
) {
    let Ok(rooms) = get_room_questions(host, room_id).await else {
        return;
    };
    for question in rooms
        .questions
        .iter()
        .filter(|q| q.state == QuestionState::Pending)
    {
        if view.derive_decider_before_close(question, closed) != view.derive_decider(question) {
            let _ = announce(host, view, question).await;
        }
    }
}

pub(crate) async fn waiting_on<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    view: &RoomView,
    actor: &Principal,
) -> Result<Vec<QuestionRecord>, HostError> {
    let rooms = get_room_questions(host, room_id).await?;
    Ok(rooms
        .questions
        .into_iter()
        .filter(|q| q.state == QuestionState::Pending && view.derive_decider(q) == *actor)
        .collect())
}

pub(crate) async fn room_of<H: Host + ?Sized>(host: &H, id: &str) -> Result<String, HostError> {
    let idx = get_question_index(host, id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("question '{id}' not found")))?;
    Ok(idx.room_id)
}

fn pending_question<'a>(
    rooms: &'a mut RoomQuestions,
    id: &str,
) -> Result<&'a mut QuestionRecord, HostError> {
    let question = rooms
        .questions
        .iter_mut()
        .find(|q| q.id == id)
        .ok_or_else(|| HostError::new("not_found", format!("question '{id}' not found")))?;
    if question.state != QuestionState::Pending {
        return Err(HostError::new("conflict", "question is not pending"));
    }
    Ok(question)
}

pub(crate) async fn handle_question_answer<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: QuestionAnswerReq,
) -> Result<QuestionAnswerRes, HostError> {
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let text = validate_question_text(&req.text, "text")?;
    let room_id = room_of(host, &req.id).await?;
    let view = load_room_view(host, &room_id).await?;
    let answered = {
        let _hold = gate.hold().await;
        let mut rooms = get_room_questions(host, &room_id).await?;
        let question = pending_question(&mut rooms, &req.id)?;
        if !view.can_decide(question, &actor) {
            return Err(HostError::new(
                "forbidden",
                "actor cannot answer this question",
            ));
        }
        question.state = QuestionState::Answered;
        question.answer = text;
        question.answered_at_ms = host.now_ms();
        question.decided_by = Some(actor.clone());
        let snapshot = question.clone();
        put_room_questions(host, &room_id, &rooms).await?;
        snapshot
    };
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
    let who = match &actor {
        Principal::Owner => "Owner".to_owned(),
        other => describe(view.snap.as_ref(), other),
    };
    let notice = format!(
        "{who} answered question {}: {}",
        answered.id, answered.answer
    );
    post_immediate_notice(host, &answered.room_id, Some(&answered.session_id), &notice).await;
    ui::emit_ui_updated(host, "question_answered").await;
    Ok(QuestionAnswerRes { question: answered })
}

pub(crate) async fn handle_question_forward<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: QuestionForwardReq,
) -> Result<QuestionAskRes, HostError> {
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let room_id = room_of(host, &req.id).await?;
    let view = load_room_view(host, &room_id).await?;
    let forwarded = {
        let _hold = gate.hold().await;
        let mut rooms = get_room_questions(host, &room_id).await?;
        let question = pending_question(&mut rooms, &req.id)?;
        if !view.can_decide(question, &actor) {
            return Err(HostError::new(
                "forbidden",
                "actor cannot forward this question",
            ));
        }
        check_forward(question, &actor, &view)?;
        if let Some(session) = actor.session_id() {
            question.chain.push(ChainEntry {
                session: session.to_owned(),
                action: Decision::Forward,
                at_ms: host.now_ms(),
                reason: req.reason.clone(),
            });
        }
        let snapshot = question.clone();
        put_room_questions(host, &room_id, &rooms).await?;
        snapshot
    };
    let waiting_on = announce(host, &view, &forwarded).await?;
    let by = describe(view.snap.as_ref(), &actor);
    let notice = format!("{by} forwarded your question to {waiting_on}");
    post_notice(host, &room_id, Some(&forwarded.session_id), &notice).await;
    ui::emit_ui_updated(host, "question_forwarded").await;
    Ok(QuestionAskRes {
        question: forwarded,
        waiting_on,
    })
}

pub(crate) async fn handle_decide<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: OpDecideReq,
) -> Result<Value, HostError> {
    if !req.id.starts_with(QUESTION_PREFIX) {
        return encode(&handle_op_decide(host, gate, req).await?);
    }
    if req.grant {
        return Err(HostError::new(
            "invalid_input",
            "grant is only valid with allow",
        ));
    }
    if req.decision != Decision::Forward {
        return Err(HostError::new(
            "invalid_input",
            "a question is answered with op answer or passed up with op decide forward",
        ));
    }
    let forward = QuestionForwardReq {
        id: req.id,
        reason: req.reason,
        actor_session: req.actor_session,
    };
    encode(&handle_question_forward(host, gate, forward).await?)
}

pub(crate) async fn handle_get<H: Host + ?Sized>(
    host: &H,
    req: OpGetReq,
) -> Result<Value, HostError> {
    if !req.id.starts_with(QUESTION_PREFIX) {
        return encode(&handle_op_get(host, req).await?);
    }
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let room_id = room_of(host, &req.id).await?;
    let question = get_question(host, &room_id, &req.id).await?;
    if !can_view_room(&question.room_id, &actor, req.room_id.as_deref()) {
        return Err(HostError::new(
            "forbidden",
            "actor cannot view this question",
        ));
    }
    let view = load_room_view(host, &room_id).await?;
    let waiting_on = waiting_label(&view, &question);
    encode(&QuestionAskRes {
        question,
        waiting_on,
    })
}

pub(crate) async fn get_question<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    id: &str,
) -> Result<QuestionRecord, HostError> {
    get_room_questions(host, room_id)
        .await?
        .questions
        .into_iter()
        .find(|q| q.id == id)
        .ok_or_else(|| HostError::new("not_found", format!("question '{id}' not found")))
}

pub(crate) async fn handle_withdraw<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: OpWithdrawReq,
) -> Result<Value, HostError> {
    if !req.id.starts_with(QUESTION_PREFIX) {
        return encode(&handle_op_withdraw(host, gate, req).await?);
    }
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let room_id = room_of(host, &req.id).await?;
    let rooms = get_room_questions(host, &room_id).await?;
    let asker = rooms
        .questions
        .iter()
        .find(|q| q.id == req.id)
        .map(|q| q.session_id.as_str())
        .ok_or_else(|| HostError::new("not_found", format!("question '{}' not found", req.id)))?;
    if actor.session_id().is_some_and(|session| session != asker) {
        return Err(HostError::new(
            "forbidden",
            "only the asker withdraws a question",
        ));
    }
    let withdrawn = withdraw_question_by_id(host, gate, (&room_id, &req.id))
        .await?
        .ok_or_else(|| HostError::new("conflict", "question is not pending"))?;
    resp_release_question(host, &withdrawn.session_id, &withdrawn.id).await?;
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
    encode(&json!({ "question": withdrawn }))
}
