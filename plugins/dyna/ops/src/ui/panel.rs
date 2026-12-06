use std::collections::BTreeMap;

use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, NodeStyle, SurfaceBg, TextSize, UiNode, UiSurface,
    UiTone,
};
use serde_json::{Value, json};

use super::{
    DETAILS_PROVIDER_ID, actor_label, collect_pending, nodes, session_label, session_names,
    surface,
};
use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::models::{Operation, QuestionRecord};

pub(super) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let (ops, questions, room_ids) = collect_pending(host).await?;
    let total = ops.len() + questions.len();
    let mut children = vec![section_heading(total)];
    if total == 0 {
        children.push(empty_row());
    } else {
        let names = session_names(host, &room_ids).await;
        for op in &ops {
            children.push(render_op_card(op, &names));
        }
        for q in &questions {
            children.push(render_question_card(q, &names));
        }
    }
    let root = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_y: Some(2),
            gap: Some(6),
            ..NodeStyle::default()
        },
        children,
    );
    Ok(surface(DETAILS_PROVIDER_ID, root))
}

fn section_heading(total: usize) -> UiNode {
    let count_tone = if total > 0 {
        UiTone::Warning
    } else {
        UiTone::Muted
    };
    let mut items = vec![
        nodes::bold("Requests", TextSize::Xs, UiTone::Default),
        nodes::mono(total.to_string(), TextSize::Xs, count_tone),
    ];
    if total > 0 {
        items.push(UiNode::StatusDot {
            tone: UiTone::Warning,
            size: Some(6),
        });
    }
    nodes::boxed(
        NodeStyle {
            padding_x: Some(8),
            padding_y: Some(2),
            ..NodeStyle::default()
        },
        vec![nodes::row(6, items)],
    )
}

fn empty_row() -> UiNode {
    nodes::boxed(
        NodeStyle {
            padding_x: Some(8),
            padding_y: Some(4),
            ..NodeStyle::default()
        },
        vec![nodes::text(
            "No pending requests",
            TextSize::Xs,
            UiTone::Muted,
        )],
    )
}

fn item_card(children: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            radius: Some(8),
            padding_x: Some(10),
            padding_y: Some(10),
            gap: Some(6),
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
        children.push(UiNode::Code {
            value: cmd.to_owned(),
            language: None,
        });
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
        vec![nodes::grow(input), answer_button],
    )
}
