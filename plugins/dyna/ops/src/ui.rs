use std::collections::BTreeMap;

use dyna_room::types::Principal;
use dyna_session_contracts::{ListNodesReq, ListNodesRes, METHOD_LIST_NODES, SESSION_TREE};
use nacho_contracts::topics;
use nacho_contracts::ui::{
    ButtonVariant, NodeStyle, UiActionReq, UiActionRes, UiNode, UiSurface, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api;
use crate::authority::load_room_view;
use crate::domain::is_expired;
use crate::host::{Gate, Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::models::{OpState, Operation, QuestionRecord, QuestionState};
use crate::question_climb;
use crate::store::{get_active_room, get_op_bucket, get_room_questions, set_active_room};

const UI_SHELL: &str = "service.ui.shell";

const STATUS_PROVIDER_ID: &str = "dyna.ops.status-pill";
const COMPOSER_PROVIDER_ID: &str = "dyna.ops.composer-banner";
const SLOT_STATUS_BAR: &str = "status_bar";
const SLOT_COMPOSER_TOP: &str = "composer_top";

#[derive(Debug, Deserialize)]
pub(crate) struct RenderSlotReq {
    slot: String,
}

pub(crate) async fn register_providers<H: Host + ?Sized>(host: &H) {
    for (id, slot) in [
        (STATUS_PROVIDER_ID, SLOT_STATUS_BAR),
        (COMPOSER_PROVIDER_ID, SLOT_COMPOSER_TOP),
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
        SLOT_STATUS_BAR => render_status_pill(host).await,
        SLOT_COMPOSER_TOP => render_composer_banner(host).await,
        _ => Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.ops",
        )),
    }
}

fn surface(id: &str, root: UiNode) -> UiSurface {
    UiSurface {
        id: id.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 10,
        root,
    }
}

pub(crate) async fn record_selection<H: Host + ?Sized>(host: &H, payload: &Value) {
    if payload.get("kind").and_then(Value::as_str) != Some("selection") {
        return;
    }
    let Some(field) = payload.get("active_room_id") else {
        return;
    };
    let room_id = field
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let _ = set_active_room(host, room_id.as_deref()).await;
}

async fn fetch_active_room<H: Host + ?Sized>(host: &H) -> Option<String> {
    get_active_room(host)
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
            let view = load_room_view(host, room_id).await?;
            let rq = get_room_questions(host, room_id).await?;
            questions.extend(rq.questions.into_iter().filter(|q| {
                q.state == QuestionState::Pending && view.derive_decider(q) == Principal::Owner
            }));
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
    if ops.is_empty() && questions.is_empty() {
        let empty = UiNode::Box {
            style: NodeStyle::default(),
            children: Vec::new(),
        };
        return Ok(surface(STATUS_PROVIDER_ID, empty));
    }
    let root = UiNode::Row {
        gap: 6,
        children: vec![
            UiNode::StatusDot {
                tone: UiTone::Warning,
                size: Some(8),
            },
            UiNode::Text {
                value: status_text(ops.len(), questions.len()),
                tone: UiTone::Warning,
                bold: true,
            },
        ],
    };
    Ok(surface(STATUS_PROVIDER_ID, root))
}

async fn render_composer_banner<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let (ops, questions, room_ids) = collect_pending(host).await?;
    if ops.is_empty() && questions.is_empty() {
        let empty = UiNode::Box {
            style: NodeStyle::default(),
            children: Vec::new(),
        };
        return Ok(surface(COMPOSER_PROVIDER_ID, empty));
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
    Ok(surface(COMPOSER_PROVIDER_ID, card))
}

async fn session_names<H: Host + ?Sized>(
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
        payload: json!({ "id": op.id, "decision": if approve { "allow" } else { "deny" } }),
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
            Ok(decide) => crate::decide::handle_op_decide(host, gate, decide)
                .await
                .map(|res| encode(&res)),
            Err(err) => Err(err),
        },
        "ops.withdraw" => match decode(strip_actor_session(req.payload)) {
            Ok(withdraw) => api::handle_op_withdraw(host, gate, withdraw)
                .await
                .map(|res| encode(&res)),
            Err(err) => Err(err),
        },
        "ops.question_answer" => match decode(normalize_question_answer_payload(
            strip_actor_session(req.payload),
        )) {
            Ok(answer) => question_climb::handle_question_answer(host, gate, answer)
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
