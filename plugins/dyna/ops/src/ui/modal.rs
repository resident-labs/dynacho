use std::collections::BTreeMap;

use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, ScrollMode, SurfaceBg, TextSize,
    UiActionTarget, UiNode, UiSurface, UiTone,
};
use serde_json::{Value, json};

use super::{
    ACTION_CLOSE_MODAL, OVERLAY_PROVIDER_ID, actor_label, collect_pending, empty_box,
    fetch_active_room, fetch_active_session, nodes, session_label, session_names, surface,
};
use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::models::{Operation, QuestionRecord};
use crate::store::{delete_requests_modal, get_requests_modal};

pub(super) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let Some(stored) = get_requests_modal(host).await? else {
        return Ok(surface(OVERLAY_PROVIDER_ID, empty_box()));
    };
    let active_room = fetch_active_room(host).await.unwrap_or_default();
    let active_session = fetch_active_session(host).await;
    if stored.room_id != active_room || stored.session_id != active_session {
        let _ = delete_requests_modal(host).await;
        return Ok(surface(OVERLAY_PROVIDER_ID, empty_box()));
    }
    let (ops, questions, room_ids) = collect_pending(host).await?;
    let names = session_names(host, &room_ids).await;
    let mut items = Vec::with_capacity(ops.len() + questions.len());
    for op in &ops {
        items.push(render_op_card(op, &names));
    }
    for q in &questions {
        items.push(render_question_card(q, &names));
    }
    Ok(surface(OVERLAY_PROVIDER_ID, overlay(items)))
}

fn overlay(items: Vec<UiNode>) -> UiNode {
    let count = items.len();
    let panel = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            max_height_pct: Some(100),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::All),
            radius: Some(12),
            ..NodeStyle::default()
        },
        vec![modal_header(count), modal_scroll(items)],
    );
    let modal = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            width: Some(520),
            ..NodeStyle::default()
        },
        vec![panel],
    );
    UiNode::Overlay {
        id: "dyna.ops.requests-modal".to_owned(),
        dim_backdrop: true,
        dismiss: Some(UiActionTarget {
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: ACTION_CLOSE_MODAL.to_owned(),
            payload: Value::Null,
        }),
        children: vec![modal],
    }
}

fn modal_scroll(items: Vec<UiNode>) -> UiNode {
    let count = items.len();
    let body = if items.is_empty() {
        vec![nodes::boxed(
            NodeStyle {
                padding_x: Some(8),
                ..NodeStyle::default()
            },
            vec![nodes::text(
                "No pending requests",
                TextSize::Sm,
                UiTone::Muted,
            )],
        )]
    } else {
        items
    };
    UiNode::Scroll {
        id: "dyna.ops.requests-modal-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            height: (count > 2).then_some(480),
            padding_x: Some(12),
            padding_y: Some(10),
            gap: Some(8),
            ..NodeStyle::default()
        },
        mode: ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: body,
    }
}

fn modal_header(count: usize) -> UiNode {
    let title = nodes::row(
        6,
        vec![
            nodes::bold("Requests", TextSize::Sm, UiTone::Default),
            nodes::text(count.to_string(), TextSize::Sm, UiTone::Muted),
        ],
    );
    let inset = nodes::boxed(
        NodeStyle {
            padding_x: Some(12),
            ..NodeStyle::default()
        },
        vec![title],
    );
    let close = UiNode::ActionButton {
        id: "dyna.ops.requests-modal.close".to_owned(),
        label: None,
        icon: Some("x".to_owned()),
        tooltip: Some("Close".to_owned()),
        variant: ButtonVariant::Icon,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_CLOSE_MODAL.to_owned(),
        payload: Value::Null,
        field_ids: Vec::new(),
        disabled: false,
    };
    let mut style = nodes::header_style();
    style.justify = Some(Justify::Between);
    nodes::boxed(style, vec![inset, close])
}

fn item_card(children: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            radius: Some(10),
            padding_x: Some(12),
            padding_y: Some(12),
            gap: Some(8),
            ..NodeStyle::default()
        },
        children,
    )
}

fn render_op_card(op: &Operation, names: &BTreeMap<String, String>) -> UiNode {
    let title = op
        .card
        .as_ref()
        .map(|c| c.title.as_str())
        .filter(|t| !t.is_empty())
        .or_else(|| (!op.summary.is_empty()).then_some(op.summary.as_str()))
        .unwrap_or(op.kind.as_str());
    let mut header = vec![UiNode::Badge {
        label: actor_label(&op.actor, names),
        tone: UiTone::Accent,
    }];
    if title != op.kind {
        header.push(nodes::mono(&op.kind, TextSize::Xs, UiTone::Muted));
    }
    let mut children = vec![
        nodes::row(6, header),
        nodes::bold(title, TextSize::Sm, UiTone::Default),
    ];
    if let Some(card) = op.card.as_ref() {
        if !card.body.is_empty() {
            children.push(nodes::text(&card.body, TextSize::Xs, UiTone::Muted));
        }
        append_card_details(&card.details, &mut children);
    }
    children.push(nodes::row(
        6,
        vec![op_decide_button(op, true), op_decide_button(op, false)],
    ));
    item_card(children)
}

fn append_card_details(details: &Value, children: &mut Vec<UiNode>) {
    let Some(map) = details.as_object() else {
        return;
    };
    for (key, value) in map {
        if key == "command" {
            continue;
        }
        append_detail_entry(key, value, children);
    }
    if let Some(cmd) = map
        .get("command")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        children.push(command_box(cmd));
    }
}

fn append_detail_entry(key: &str, value: &Value, children: &mut Vec<UiNode>) {
    match value {
        Value::Null => {}
        Value::String(s) if s.is_empty() => {}
        Value::String(s) => children.push(detail_kv_row(key, s)),
        Value::Bool(b) => children.push(detail_kv_row(key, if *b { "true" } else { "false" })),
        Value::Number(n) => children.push(detail_kv_row(key, &n.to_string())),
        Value::Array(items) => append_detail_array(key, items, children),
        Value::Object(_) => children.push(detail_kv_row(key, &value.to_string())),
    }
}

fn detail_kv_row(key: &str, value: &str) -> UiNode {
    nodes::row(
        6,
        vec![
            nodes::text(format!("{key}:"), TextSize::Xs, UiTone::Muted),
            nodes::mono(value, TextSize::Xs, UiTone::Default),
        ],
    )
}

fn append_detail_array(key: &str, items: &[Value], children: &mut Vec<UiNode>) {
    if items.is_empty() {
        children.push(detail_kv_row(key, "[]"));
        return;
    }
    let mut list = vec![nodes::text(format!("{key}:"), TextSize::Xs, UiTone::Muted)];
    for item in items {
        let rendered = match item {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        list.push(nodes::boxed(
            NodeStyle {
                padding_x: Some(8),
                ..NodeStyle::default()
            },
            vec![nodes::mono(rendered, TextSize::Xs, UiTone::Default)],
        ));
    }
    children.push(nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            ..NodeStyle::default()
        },
        list,
    ));
}

fn command_box(command: &str) -> UiNode {
    UiNode::Code {
        value: command.to_owned(),
        language: None,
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

fn render_question_card(q: &QuestionRecord, names: &BTreeMap<String, String>) -> UiNode {
    let mut header = vec![UiNode::Badge {
        label: session_label(&q.session_id, names),
        tone: UiTone::Accent,
    }];
    if q.blocked {
        header.push(UiNode::Badge {
            label: "blocked".to_owned(),
            tone: UiTone::Warning,
        });
    }
    let mut children = vec![
        nodes::row(6, header),
        nodes::bold(&q.text, TextSize::Sm, UiTone::Default),
    ];
    if !q.meanwhile.trim().is_empty() {
        children.push(nodes::text(
            format!("Meanwhile: {}", q.meanwhile),
            TextSize::Xs,
            UiTone::Muted,
        ));
    }
    children.push(question_answer_row(q));
    item_card(children)
}

fn question_answer_row(q: &QuestionRecord) -> UiNode {
    let field_id = format!("dyna_q_answer_{}", q.id);
    let input = UiNode::TextInput {
        field_id: field_id.clone(),
        placeholder: "Type answer...".to_owned(),
        value: String::new(),
        icon: None,
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: None,
    };
    let grown_input = nodes::grow(input);
    let answer_button = UiNode::ActionButton {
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
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![grown_input, answer_button],
    )
}
