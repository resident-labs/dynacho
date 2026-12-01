use dyna_room::types::SessionState;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, TextSize, UiNode, UiTone,
    WindowRegion,
};
use serde_json::json;

use super::nodes::{self, Action};
use crate::manifest::SERVICE;
use crate::ops::{RoomSummary, SessionSummary};
use crate::panel::toggle;
use crate::ui::{UI_PLUGIN_ID, UI_SERVICE};

pub(crate) fn clean_title(raw: &str, max_chars: usize) -> String {
    let single: String = raw.split_whitespace().collect::<Vec<&str>>().join(" ");
    if single.chars().count() <= max_chars {
        return single;
    }
    let prefix: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

pub(crate) fn header(room: &RoomSummary, selected: &SessionSummary, panel_open: bool) -> UiNode {
    let (label, tone) = match (selected.session.state, selected.busy) {
        (SessionState::Closed, _) => ("closed", UiTone::Danger),
        (SessionState::Closing, _) => ("closing", UiTone::Warning),
        (_, true) => ("busy", UiTone::Success),
        (_, false) => ("idle", UiTone::Muted),
    };
    let back = Action::new(
        &format!("conv-back-{}", room.id),
        UI_SERVICE,
        "ui.select_room",
    )
    .plugin_id(UI_PLUGIN_ID)
    .icon("arrow-left")
    .label(&room.name)
    .tooltip("Back to the room")
    .variant(ButtonVariant::Ghost)
    .payload(json!({ "room_id": room.id }))
    .build();
    let title = clean_title(&selected.session.name, 40);
    let left = vec![
        nodes::row(
            6,
            vec![
                back,
                nodes::text("/", TextSize::Sm, UiTone::Muted),
                nodes::bold(title, TextSize::Sm, UiTone::Default),
            ],
        ),
        nodes::badge(label, tone),
    ];
    let bar_children = vec![
        nodes::row(10, left),
        nodes::row(8, vec![toggle::right_actions(panel_open)]),
    ];
    nodes::boxed(header_style(), bar_children)
}

pub(crate) fn room_header(room: &RoomSummary) -> UiNode {
    let (label, tone, toggle) = if room.paused {
        ("Paused", UiTone::Warning, "Resume")
    } else {
        ("Active", UiTone::Success, "Pause")
    };
    let pause = Action::new(
        &format!("dyna.rooms.toggle_pause.{}", room.id),
        SERVICE,
        "rooms.set_paused",
    )
    .label(toggle)
    .payload(json!({ "room_id": room.id, "paused": !room.paused }))
    .build();
    let left = vec![
        nodes::bold(clean_title(&room.name, 40), TextSize::Sm, UiTone::Default),
        nodes::badge(label, tone),
    ];
    let bar_children = vec![nodes::row(10, left), nodes::row(8, vec![pause])];
    nodes::boxed(header_style(), bar_children)
}

fn header_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        height: Some(46),
        padding_x: Some(18),
        border: Some(BorderSide::Bottom),
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        window_region: WindowRegion::Drag,
        ..NodeStyle::default()
    }
}
