mod modal;
mod nodes;
mod row;

use std::collections::BTreeMap;

use dyna_room::types::Principal;
use dyna_session_contracts::{ListNodesReq, ListNodesRes, METHOD_LIST_NODES, SESSION_TREE};
use nacho_contracts::topics;
use nacho_contracts::ui::{NodeStyle, UiActionReq, UiActionRes, UiNode, UiSurface};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api;
use crate::authority::load_room_view;
use crate::domain::is_expired;
use crate::host::{Gate, Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::models::{OpState, Operation, QuestionRecord, QuestionState};
use crate::question_climb;
use crate::store::{
    RequestsModal, delete_requests_modal, get_active_room, get_active_session, get_op_bucket,
    get_room_questions, set_active_room, set_active_session, set_requests_modal,
};

const UI_SHELL: &str = "service.ui.shell";

pub(super) const DETAILS_PROVIDER_ID: &str = "dyna.ops.requests-row";
pub(super) const OVERLAY_PROVIDER_ID: &str = "dyna.ops.requests-modal";
pub(super) const SLOT_DETAILS_PANEL: &str = "dyna_rooms_details_panel";
pub(super) const SLOT_DETAILS_OVERLAY: &str = "dyna_rooms_details_overlay";
pub(super) const ACTION_OPEN_MODAL: &str = "ops.open_requests_modal";
pub(super) const ACTION_CLOSE_MODAL: &str = "ops.close_requests_modal";

#[derive(Debug, Deserialize)]
pub(crate) struct RenderSlotReq {
    slot: String,
}

pub(crate) async fn register_providers<H: Host + ?Sized>(host: &H) {
    let _ = delete_requests_modal(host).await;
    for (id, slot) in [
        (DETAILS_PROVIDER_ID, SLOT_DETAILS_PANEL),
        (OVERLAY_PROVIDER_ID, SLOT_DETAILS_OVERLAY),
    ] {
        let provider = json!({
            "id": id,
            "plugin_id": ID,
            "service": SERVICE,
            "slot": slot,
            "priority": 10,
        });
        let _ = host.call(UI_SHELL, "register_slot_provider", provider).await;
    }
}

pub(crate) async fn unregister_providers<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(UI_SHELL, "unregister_plugin", json!({ "plugin_id": ID }))
        .await;
}

pub(crate) async fn emit_ui_updated<H: Host + ?Sized>(host: &H, kind: &str) {
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "kind": kind, "plugin_id": ID }))
        .await;
}

pub(crate) async fn render_ui<H: Host + ?Sized>(
    host: &H,
    req: RenderSlotReq,
) -> Result<UiSurface, HostError> {
    match req.slot.as_str() {
        SLOT_DETAILS_PANEL => row::render(host).await,
        SLOT_DETAILS_OVERLAY => modal::render(host).await,
        _ => Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.ops",
        )),
    }
}

pub(super) fn surface(id: &str, root: UiNode) -> UiSurface {
    UiSurface {
        id: id.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 10,
        root,
    }
}

pub(super) fn empty_box() -> UiNode {
    UiNode::Box {
        style: NodeStyle::default(),
        children: Vec::new(),
    }
}

fn trimmed_field(payload: &Value, key: &str) -> Option<Option<String>> {
    payload.get(key).map(|field| {
        field
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

pub(crate) async fn record_selection<H: Host + ?Sized>(host: &H, payload: &Value) {
    if payload.get("kind").and_then(Value::as_str) != Some("selection") {
        return;
    }
    let next_room = trimmed_field(payload, "active_room_id");
    let next_session = trimmed_field(payload, "active_session_id");
    if next_room.is_none() && next_session.is_none() {
        return;
    }
    let prev_room = fetch_active_room(host).await;
    let prev_session = fetch_active_session(host).await;
    let mut changed = false;
    if let Some(room_id) = next_room {
        changed |= room_id != prev_room || room_id.is_none();
        let _ = set_active_room(host, room_id.as_deref()).await;
    }
    if let Some(session_id) = next_session {
        changed |= session_id != prev_session;
        let _ = set_active_session(host, session_id.as_deref()).await;
    }
    if changed {
        let _ = delete_requests_modal(host).await;
    }
}

pub(super) async fn fetch_active_room<H: Host + ?Sized>(host: &H) -> Option<String> {
    get_active_room(host)
        .await
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
}

pub(super) async fn fetch_active_session<H: Host + ?Sized>(host: &H) -> Option<String> {
    get_active_session(host)
        .await
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
}

async fn collect_room_ids<H: Host + ?Sized>(host: &H) -> Vec<String> {
    let mut ids: Vec<String> = fetch_active_room(host).await.into_iter().collect();
    ids.push(String::new());
    ids
}

pub(super) type Pending = (Vec<Operation>, Vec<QuestionRecord>, Vec<String>);

pub(super) async fn collect_pending<H: Host + ?Sized>(host: &H) -> Result<Pending, HostError> {
    let room_ids = collect_room_ids(host).await;
    let now = host.now_ms();
    let mut ops = Vec::new();
    let mut questions = Vec::new();
    for room_id in &room_ids {
        let (room_ops, room_questions) = collect_room_pending(host, room_id, now).await?;
        ops.extend(room_ops);
        questions.extend(room_questions);
    }
    ops.sort_by(|a, b| {
        a.created_at_ms
            .cmp(&b.created_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    questions.sort_by(|a, b| {
        a.asked_at_ms
            .cmp(&b.asked_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok((ops, questions, room_ids))
}

async fn collect_room_pending<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    now: i64,
) -> Result<(Vec<Operation>, Vec<QuestionRecord>), HostError> {
    let bucket = get_op_bucket(host, room_id).await?;
    if room_id.is_empty() {
        let ops = bucket
            .ops
            .into_iter()
            .filter(|op| {
                op.state == OpState::Pending
                    && !is_expired(op, now)
                    && op.decider.as_ref().is_none_or(|d| *d == Principal::Owner)
            })
            .collect();
        return Ok((ops, Vec::new()));
    }
    let view = load_room_view(host, room_id).await?;
    let ops = bucket
        .ops
        .into_iter()
        .filter(|op| {
            op.state == OpState::Pending
                && !is_expired(op, now)
                && view.derive_decider(op) == Principal::Owner
        })
        .collect();
    let rq = get_room_questions(host, room_id).await?;
    let questions = rq
        .questions
        .into_iter()
        .filter(|q| {
            q.state == QuestionState::Pending && view.derive_decider(q) == Principal::Owner
        })
        .collect();
    Ok((ops, questions))
}

pub(super) async fn session_names<H: Host + ?Sized>(
    host: &H,
    room_ids: &[String],
) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for room_id in room_ids.iter().filter(|id| !id.is_empty()) {
        let req = ListNodesReq {
            scope_id: Some(room_id.clone()),
            include_inactive: true,
        };
        if let Ok(listed) =
            call_json::<_, _, ListNodesRes>(host, SESSION_TREE, METHOD_LIST_NODES, &req).await
        {
            for node in listed.nodes {
                if let Some(name) = node.name.filter(|n| !n.is_empty()) {
                    names.insert(node.session_id, name);
                }
            }
        }
    }
    names
}

pub(super) fn session_label(id: &str, names: &BTreeMap<String, String>) -> String {
    names.get(id).cloned().unwrap_or_else(|| id.to_owned())
}

pub(super) fn actor_label(actor: &Principal, names: &BTreeMap<String, String>) -> String {
    match actor {
        Principal::Owner => "owner".to_owned(),
        Principal::Engine => "engine".to_owned(),
        Principal::Service { name } => name.clone(),
        Principal::Session { session } => session_label(session, names),
    }
}

pub(crate) async fn handle_action<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: UiActionReq,
) -> UiActionRes {
    let outcome = match req.action_id.as_str() {
        ACTION_OPEN_MODAL => set_modal_open(host, true).await,
        ACTION_CLOSE_MODAL => set_modal_open(host, false).await,
        "ops.decide" => handle_decide_action(host, gate, req.payload).await,
        "ops.withdraw" => handle_withdraw_action(host, gate, req.payload).await,
        "ops.question_answer" => handle_question_answer_action(host, gate, req.payload).await,
        action_id => {
            return UiActionRes {
                ok: false,
                message: Some(format!("unknown action '{action_id}'")),
                data: Value::Null,
            };
        }
    };
    match outcome {
        Ok(data) => UiActionRes {
            ok: true,
            message: None,
            data,
        },
        Err(err) => UiActionRes {
            ok: false,
            message: Some(format!("{}: {}", err.code, err.message)),
            data: Value::Null,
        },
    }
}

async fn set_modal_open<H: Host + ?Sized>(host: &H, open: bool) -> Result<Value, HostError> {
    if open {
        let modal = RequestsModal {
            room_id: fetch_active_room(host).await.unwrap_or_default(),
            session_id: fetch_active_session(host).await,
        };
        set_requests_modal(host, &modal).await?;
    } else {
        delete_requests_modal(host).await?;
    }
    emit_ui_updated(host, "requests_modal").await;
    Ok(Value::Null)
}

async fn handle_decide_action<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: Value,
) -> Result<Value, HostError> {
    let decide = decode(strip_actor_session(payload))?;
    let res = crate::decide::handle_op_decide(host, gate, decide).await?;
    encode(&res)
}

async fn handle_withdraw_action<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: Value,
) -> Result<Value, HostError> {
    let withdraw = decode(strip_actor_session(payload))?;
    let res = api::handle_op_withdraw(host, gate, withdraw).await?;
    encode(&res)
}

async fn handle_question_answer_action<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: Value,
) -> Result<Value, HostError> {
    let answer = decode(normalize_question_answer_payload(strip_actor_session(
        payload,
    )))?;
    let res = question_climb::handle_question_answer(host, gate, answer).await?;
    encode(&res)
}

fn strip_actor_session(mut payload: Value) -> Value {
    if let Value::Object(map) = &mut payload {
        map.remove("actor_session");
    }
    payload
}

fn normalize_question_answer_payload(payload: Value) -> Value {
    let Value::Object(mut map) = payload else {
        return payload;
    };
    let fields = map.remove("fields");
    let answer_field = map.remove("answer_field");
    let has_text = map
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if !has_text {
        let name = answer_field
            .as_ref()
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                map.get("id")
                    .and_then(Value::as_str)
                    .map(|id| format!("dyna_q_answer_{id}"))
            });
        let text = name
            .and_then(|name| fields.as_ref()?.get(name)?.as_str().map(str::to_owned));
        if let Some(text) = text {
            map.insert("text".to_owned(), Value::String(text));
        }
    }
    Value::Object(map)
}
