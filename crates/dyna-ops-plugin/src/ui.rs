use std::collections::BTreeMap;

use dyna_room::types::Principal;
use nacho_contracts::services;
use nacho_contracts::topics;
use nacho_contracts::ui::{
    ButtonVariant, NodeStyle, RegisterUiProviderReq, UiActionReq, UiActionRes, UiNode, UiRenderReq, UiSlot, UiSurface,
    UiTone, UnregisterPluginUiReq,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::domain::is_expired;
use crate::api;
use crate::host::{Gate, Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, ROOMS_SERVICE, SERVICE};
use crate::models::{OpState, Operation, QuestionRecord, QuestionState};
use crate::store::{get_op_bucket, get_room_questions};

const UI_SERVICE: &str = "service.dyna_ui";

const STATUS_PROVIDER_ID: &str = "dyna.ops.status-pill";
const COMPOSER_PROVIDER_ID: &str = "dyna.ops.composer-banner";
const SLOT_STATUS_BAR: &str = "status_bar";
const SLOT_COMPOSER_TOP: &str = "composer_top";

#[derive(Debug, Default, Deserialize)]
struct UiSelectionView {
    #[serde(default)]
    active_room_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ListSessionsLite {
    #[serde(default)]
    sessions: Vec<SessionSummaryLite>,
}

#[derive(Debug, Deserialize)]
struct SessionSummaryLite {
    session: SessionNameOnly,
}

#[derive(Debug, Deserialize)]
struct SessionNameOnly {
    id: String,
    #[serde(default)]
    name: String,
}

pub(crate) async fn register_providers<H: Host + ?Sized>(host: &H) {
    let providers = [
        RegisterUiProviderReq {
            id: STATUS_PROVIDER_ID.to_owned(),
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            slot: UiSlot::Named {
                name: SLOT_STATUS_BAR.to_owned(),
            },
            priority: 10,
        },
        RegisterUiProviderReq {
            id: COMPOSER_PROVIDER_ID.to_owned(),
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            slot: UiSlot::Named {
                name: SLOT_COMPOSER_TOP.to_owned(),
            },
            priority: 10,
        },
    ];
    for provider in providers {
        if let Ok(payload) = encode(&provider) {
            let _ = host.call(services::UI, "register_provider", payload).await;
        }
    }
}

pub(crate) async fn unregister_providers<H: Host + ?Sized>(host: &H) {
    let req = UnregisterPluginUiReq {
        plugin_id: ID.to_owned(),
    };
    if let Ok(payload) = encode(&req) {
        let _ = host.call(services::UI, "unregister_plugin", payload).await;
    }
}

pub(crate) async fn emit_ui_updated<H: Host + ?Sized>(host: &H, kind: &str) {
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "kind": kind, "plugin_id": ID }))
        .await;
}

pub(crate) async fn render_ui<H: Host + ?Sized>(
    host: &H,
    req: UiRenderReq,
) -> Result<UiSurface, HostError> {
    match req.slot {
        Some(UiSlot::Named { ref name }) if name == SLOT_STATUS_BAR => {
            render_status_pill(host).await
        }
        Some(UiSlot::Named { ref name }) if name == SLOT_COMPOSER_TOP => {
            render_composer_banner(host).await
        }
        _ => Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.ops",
        )),
    }
}

fn surface(id: &str, slot: &str, root: UiNode) -> UiSurface {
    UiSurface {
        id: id.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        slot: UiSlot::Named {
            name: slot.to_owned(),
        },
        priority: 10,
        root,
    }
}

async fn fetch_active_room<H: Host + ?Sized>(host: &H) -> Option<String> {
    let sel = call_json::<_, _, UiSelectionView>(host, UI_SERVICE, "get_selection", &Value::Null)
        .await
        .unwrap_or_default();
    sel.active_room_id.filter(|s| !s.trim().is_empty())
}

async fn collect_room_ids<H: Host + ?Sized>(host: &H) -> Vec<String> {
    let mut ids: Vec<String> = fetch_active_room(host).await.into_iter().collect();
    ids.push(String::new());
    ids
}

type Pending = (Vec<Operation>, Vec<QuestionRecord>, Vec<String>);

async fn collect_pending<H: Host + ?Sized>(host: &H) -> Result<Pending, HostError> {
    let room_ids = collect_room_ids(host).await;
    let now = host.now_ms();
    let mut ops = Vec::new();
    let mut questions = Vec::new();
    for room_id in &room_ids {
        let bucket = get_op_bucket(host, room_id).await?;
        for op in bucket.ops {
            if op.state == OpState::Pending && !is_expired(&op, now) {
                ops.push(op);
            }
        }
        if !room_id.is_empty() {
            let rq = get_room_questions(host, room_id).await?;
            for q in rq.questions {
                if q.state == QuestionState::Pending {
                    questions.push(q);
                }
            }
        }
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

fn status_text(ops_count: usize, questions_count: usize) -> String {
    let total = ops_count + questions_count;
    if total == 0 {
        return "No pending approvals".to_owned();
    }
    let op_word = if ops_count == 1 {
        "approval"
    } else {
        "approvals"
    };
    let q_word = if questions_count == 1 {
        "question"
    } else {
        "questions"
    };
    format!("Needs you: {total} pending ({ops_count} {op_word}, {questions_count} {q_word})")
}

async fn render_status_pill<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let (ops, questions, _) = collect_pending(host).await?;
    let total = ops.len() + questions.len();
    let tone = if total > 0 {
        UiTone::Warning
    } else {
        UiTone::Muted
    };
    let root = UiNode::Row {
        gap: 6,
        children: vec![
            UiNode::StatusDot {
                tone,
                size: Some(8),
            },
            UiNode::Text {
                value: status_text(ops.len(), questions.len()),
                tone,
                bold: total > 0,
            },
        ],
    };
    Ok(surface(STATUS_PROVIDER_ID, SLOT_STATUS_BAR, root))
}

async fn render_composer_banner<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let (ops, questions, room_ids) = collect_pending(host).await?;
    if ops.is_empty() && questions.is_empty() {
        let empty = UiNode::Box {
            style: NodeStyle::default(),
            children: Vec::new(),
        };
        return Ok(surface(COMPOSER_PROVIDER_ID, SLOT_COMPOSER_TOP, empty));
    }
    let names = session_names(host, &room_ids).await;
    let mut children = Vec::with_capacity(ops.len() + questions.len());
    for op in &ops {
        children.push(render_pending_op(op, &names));
    }
    for q in &questions {
        children.push(render_pending_question(q, &names));
    }
    let card = UiNode::Card {
        title: Some("Needs you".to_owned()),
        tone: UiTone::Warning,
        children,
    };
    Ok(surface(COMPOSER_PROVIDER_ID, SLOT_COMPOSER_TOP, card))
}

async fn session_names<H: Host + ?Sized>(
    host: &H,
    room_ids: &[String],
) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for room_id in room_ids.iter().filter(|id| !id.is_empty()) {
        let req = json!({ "room_id": room_id });
        if let Ok(listed) =
            call_json::<_, _, ListSessionsLite>(host, ROOMS_SERVICE, "list_sessions", &req).await
        {
            for entry in listed.sessions {
                if !entry.session.name.is_empty() {
                    names.insert(entry.session.id, entry.session.name);
                }
            }
        }
    }
    names
}

fn session_label(id: &str, names: &BTreeMap<String, String>) -> String {
    names.get(id).cloned().unwrap_or_else(|| id.to_owned())
}

fn actor_label(actor: &Principal, names: &BTreeMap<String, String>) -> String {
    match actor {
        Principal::Owner => "owner".to_owned(),
        Principal::Engine => "engine".to_owned(),
        Principal::Service { name } => name.clone(),
        Principal::Session { session } => session_label(session, names),
    }
}

fn render_pending_op(op: &Operation, names: &BTreeMap<String, String>) -> UiNode {
    let summary = if op.summary.is_empty() {
        op.kind.clone()
    } else {
        op.summary.clone()
    };
    UiNode::Column {
        gap: 4,
        children: vec![
            UiNode::Row {
                gap: 6,
                children: vec![
                    UiNode::Badge {
                        label: actor_label(&op.actor, names),
                        tone: UiTone::Accent,
                    },
                    UiNode::Text {
                        value: format!("{}: {summary}", op.kind),
                        tone: UiTone::Default,
                        bold: true,
                    },
                ],
            },
            UiNode::Row {
                gap: 6,
                children: vec![op_decide_button(op, true), op_decide_button(op, false)],
            },
        ],
    }
}

fn op_decide_button(op: &Operation, approve: bool) -> UiNode {
    let (suffix, label, variant) = if approve {
        ("approve", "Approve", ButtonVariant::Primary)
    } else {
        ("deny", "Deny", ButtonVariant::Danger)
    };
    UiNode::ActionButton {
        id: format!("dyna.ops.{suffix}.{}", op.id),
        label: Some(label.to_owned()),
        icon: None,
        tooltip: None,
        variant,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "ops.decide".to_owned(),
        payload: json!({ "id": op.id, "approve": approve }),
        field_ids: Vec::new(),
        disabled: false,
    }
}

fn render_pending_question(q: &QuestionRecord, names: &BTreeMap<String, String>) -> UiNode {
    let mut header = vec![
        UiNode::Badge {
            label: session_label(&q.session_id, names),
            tone: UiTone::Accent,
        },
        UiNode::Text {
            value: q.text.clone(),
            tone: UiTone::Default,
            bold: true,
        },
    ];
    if q.blocked {
        header.push(UiNode::Badge {
            label: "blocked".to_owned(),
            tone: UiTone::Warning,
        });
    }
    UiNode::Column {
        gap: 4,
        children: vec![
            UiNode::Row {
                gap: 6,
                children: header,
            },
            UiNode::Text {
                value: format!("Meanwhile: {}", q.meanwhile),
                tone: UiTone::Muted,
                bold: false,
            },
            question_answer_row(q),
        ],
    }
}

fn question_answer_row(q: &QuestionRecord) -> UiNode {
    let field_id = format!("dyna_q_answer_{}", q.id);
    UiNode::Row {
        gap: 6,
        children: vec![
            UiNode::TextInput {
                field_id: field_id.clone(),
                placeholder: "Type answer...".to_owned(),
                value: String::new(),
                icon: None,
                shortcut_hint: None,
                masked: false,
                service: SERVICE.to_owned(),
                plugin_id: ID.to_owned(),
                submit_action: Some("ops.question_answer".to_owned()),
            },
            UiNode::ActionButton {
                id: format!("dyna.ops.answer.{}", q.id),
                label: Some("Answer".to_owned()),
                icon: None,
                tooltip: None,
                variant: ButtonVariant::Primary,
                service: SERVICE.to_owned(),
                plugin_id: ID.to_owned(),
                action_id: "ops.question_answer".to_owned(),
                payload: json!({ "id": q.id, "answer_field": field_id }),
                field_ids: vec![field_id],
                disabled: false,
            },
        ],
    }
}

pub(crate) async fn handle_action<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: UiActionReq,
) -> UiActionRes {
    let outcome = match req.action_id.as_str() {
        "ops.decide" => match decode(strip_actor_session(req.payload)) {
            Ok(decide) => api::handle_op_decide(host, gate, ID, decide)
                .await
                .map(|res| encode(&res)),
            Err(err) => Err(err),
        },
        "ops.withdraw" => match decode(strip_actor_session(req.payload)) {
            Ok(withdraw) => api::handle_op_withdraw(host, gate, ID, withdraw)
                .await
                .map(|res| encode(&res)),
            Err(err) => Err(err),
        },
        "ops.question_answer" => match decode(normalize_question_answer_payload(req.payload)) {
            Ok(answer) => api::handle_question_answer(host, gate, answer)
                .await
                .map(|res| encode(&res)),
            Err(err) => Err(err),
        },
        action_id => {
            return UiActionRes {
                ok: false,
                message: Some(format!("unknown action '{action_id}'")),
                data: Value::Null,
            };
        }
    };
    match outcome.and_then(|data| data) {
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
