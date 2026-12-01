use dyna_ui_nodes::{self as nodes, Action};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode,
    UiSurface, UiTone,
};
use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE, TOPIC_ROOM_PAUSED};
use crate::rooms;
use crate::shell::{self, NOTICE_PROVIDER_ID, VIEW_ROOMS, VIEW_SESSION};
use crate::store;

const ROOMS_PANE: &str = "Settings > Rooms";
pub(crate) const ACTION_DISMISS_NOTICE: &str = "ui.dismiss_notice";

pub(crate) async fn on_event<H: Host + ?Sized>(
    host: &H,
    topic: &str,
    _data: Value,
) -> Result<(), HostError> {
    if topic != TOPIC_ROOM_PAUSED {
        return Ok(());
    }
    store::set_notice(host, "").await?;
    leave_paused_room(host).await
}

pub(crate) async fn render_notice<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let message = store::notice(host).await?;
    if message.is_empty() {
        return Err(HostError::new("empty", "no active notice"));
    }
    Ok(shell::surface(NOTICE_PROVIDER_ID, notice_row(message)))
}

fn notice_row(message: String) -> UiNode {
    let dismiss = Action::new(ID, "dyna.ui.home.notice-dismiss", SERVICE, ACTION_DISMISS_NOTICE)
        .icon("x")
        .tooltip("Dismiss")
        .variant(ButtonVariant::Icon)
        .payload(Value::Null)
        .build();
    let left = nodes::row(
        8,
        vec![
            nodes::icon("info", 14, UiTone::Muted),
            nodes::text(message, TextSize::Xs, UiTone::Default),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(10),
            padding_x: Some(14),
            padding_y: Some(6),
            radius: Some(10),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![left, dismiss],
    )
}

async fn leave_paused_room<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let studio = store::studio_view(host).await?;
    if studio.active_view != VIEW_ROOMS && studio.active_view != VIEW_SESSION {
        return Ok(());
    }
    let selected = store::get_selection(host).await?.active_room_id;
    let mut paused = None;
    for room in rooms::list_rooms(host).await? {
        if room.paused && selected.as_deref() == Some(room.id.as_str()) {
            paused = Some(room);
        }
    }
    let Some(room) = paused else {
        return Ok(());
    };
    let notice = format!("Paused {}. It's in {ROOMS_PANE}.", room.name);
    store::set_notice(host, &notice).await?;
    api::select_home(host).await?;
    Ok(())
}
