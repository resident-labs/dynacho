use dyna_room::api::{PostRes, RoomTree};
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{Axis, BorderSide, NodeStyle, TextSize, UiNode, UiTone};
use serde_json::Value;

use crate::chat::attachments::{self, AttachmentMeta};
use crate::chat::nodes;
use crate::ui_feed::{self, CHAR_TENTHS_PX, COLUMN_AT_920};

use super::ToolResult;
use super::tools::{arg_str, is_ok};

const RULE_GAP: u16 = 15;
const BODY_OPACITY: u8 = 60;
const TOOL_HEADER_PAD_Y: u16 = 2;

pub(crate) struct PostPlace<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) room: &'a str,
    pub(crate) tree: RoomTree,
}

impl PostPlace<'_> {
    fn destination(&self, event: &SessionEvent, result: Option<&ToolResult>) -> String {
        let typed: Vec<String> = event
            .payload
            .get("arguments")
            .and_then(|args| args.get("mentions"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if typed.is_empty() {
            return format!("#{}", self.room);
        }
        let sent = result
            .filter(|item| is_ok(item))
            .and_then(|item| serde_json::from_str::<PostRes>(&item.output).ok());
        let mut names: Vec<String> = match sent {
            Some(sent) => sent
                .delivered_to
                .iter()
                .filter_map(|id| self.tree.sessions.get(id))
                .map(|session| session.name.clone())
                .collect(),
            None => self.tree.mention_names(self.session_id, &typed),
        };
        if names.is_empty() {
            names.push("no one".to_owned());
        }
        format!("{} in #{}", names.join(", "), self.room)
    }
}

pub(super) fn sent(
    event: &SessionEvent,
    result: Option<&ToolResult>,
    place: &PostPlace<'_>,
) -> UiNode {
    let column = sent_column(event, result, place);
    let rule = nodes::boxed(
        NodeStyle {
            width: Some(1),
            border: Some(BorderSide::Left),
            ..NodeStyle::default()
        },
        Vec::new(),
    );
    let column = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            gap: Some(4),
            ..NodeStyle::default()
        },
        column,
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(RULE_GAP),
            padding_y: Some(TOOL_HEADER_PAD_Y),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        vec![rule, column],
    )
}

fn sent_column(
    event: &SessionEvent,
    result: Option<&ToolResult>,
    place: &PostPlace<'_>,
) -> Vec<UiNode> {
    let budget = usize::from((COLUMN_AT_920 - 1 - RULE_GAP) * 10 / CHAR_TENTHS_PX);
    let sent_res = result
        .filter(|item| is_ok(item))
        .and_then(|item| serde_json::from_str::<PostRes>(&item.output).ok());
    let mut column = vec![ui_feed::target_line(&place.destination(event, result), budget)];
    let text = arg_str(event, "text").unwrap_or_default();
    let has_attachments = sent_res
        .as_ref()
        .is_some_and(|res| !res.attachments.is_empty());
    if !text.trim().is_empty() || !has_attachments {
        let body = nodes::boxed(
            NodeStyle {
                opacity: Some(BODY_OPACITY),
                ..NodeStyle::default()
            },
            vec![nodes::post_body(format!("sent-post-{}", event.seq), text)],
        );
        column.push(body);
    }
    if let Some(res) = sent_res.as_ref() {
        let id_prefix = format!("sent-att-{}", event.seq);
        let meta = AttachmentMeta {
            id_prefix: &id_prefix,
            sender: None,
            timestamp: None,
        };
        if let Some(att_node) = attachments::render(&res.attachments, &meta) {
            column.push(att_node);
        }
    }
    if let Some(item) = result.filter(|item| !is_ok(item)) {
        let reason = if item.output.is_empty() {
            &item.summary
        } else {
            &item.output
        };
        let line = format!("Not sent: {reason}");
        column.push(nodes::text(line, TextSize::Xs, UiTone::Danger));
    }
    column
}
