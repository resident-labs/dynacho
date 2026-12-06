use dyna_room::api::SessionSummary;
use nacho_contracts::ui::{Axis, NodeStyle, TextSize, UiNode, UiSurface, UiTone};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{holds, nodes};
use crate::host::{Host, call_json};
use crate::ui::UI_SHELL;

pub(crate) const SLOT_ROOM_DETAILS: &str = "room_details";

#[derive(Deserialize)]
struct ShellExtRes {
    #[serde(default)]
    slot_providers: Vec<SlotProviderEntry>,
}

#[derive(Deserialize)]
struct SlotProviderEntry {
    id: String,
    service: String,
    slot: String,
    #[serde(default)]
    priority: i32,
}

async fn detail_sections<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Vec<UiNode> {
    let Ok(ext) = call_json::<_, _, ShellExtRes>(host, UI_SHELL, "list_extensions", &Value::Null).await
    else {
        return Vec::new();
    };
    let mut providers: Vec<SlotProviderEntry> = ext
        .slot_providers
        .into_iter()
        .filter(|p| p.slot == SLOT_ROOM_DETAILS)
        .collect();
    providers.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
    let req = json!({
        "slot": SLOT_ROOM_DETAILS,
        "room_id": room_id,
        "session_id": session_id,
    });
    let mut nodes = Vec::new();
    for provider in providers {
        if let Ok(surface) = call_json::<_, _, UiSurface>(host, &provider.service, "render_ui", &req).await {
            nodes.push(surface.root);
        }
    }
    nodes
}

pub(crate) async fn render<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    sessions: &[SessionSummary],
) -> UiNode {
    let child_count = holds::children(sessions, session_id).len();
    let contributed = detail_sections(host, room_id, session_id).await;
    nodes::frame(vec![header(), body(child_count, contributed)])
}

fn header() -> UiNode {
    let title = nodes::row(
        6,
        vec![
            nodes::icon("info", 13, UiTone::Muted),
            nodes::bold("Details", TextSize::Sm, UiTone::Default),
        ],
    );
    let inset = nodes::boxed(
        NodeStyle {
            padding_x: Some(12),
            ..NodeStyle::default()
        },
        vec![title],
    );
    nodes::boxed(nodes::header_style(), vec![inset])
}

fn body(child_count: usize, contributed: Vec<UiNode>) -> UiNode {
    let mut children = vec![holds::section(child_count)];
    children.extend(contributed);
    UiNode::Scroll {
        id: "dyna.rooms.panel-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(12),
            padding_y: Some(10),
            gap: Some(6),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children,
    }
}
