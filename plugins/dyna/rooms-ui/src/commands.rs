use dyna_room::api::SessionSummary;
use nacho_contracts::commands::{RunCommandReq, RunCommandRes};
use nacho_contracts::services;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::nodes::{self, Action};
use crate::host::{Host, HostError, call_json};
use crate::manifest::SERVICE;
use crate::rooms;
use crate::store::{self, NS_STATE};
use crate::ui;

const BANNER_KEY: &str = "ui_room_banner";
pub(crate) const ACTION_DISMISS_BANNER: &str = "rooms.dismiss_banner";

#[derive(Serialize, Deserialize)]
struct Banner {
    room_id: String,
    text: String,
    error: bool,
}

pub(crate) async fn from_composer<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    sessions: &[SessionSummary],
    text: String,
) -> Result<Option<String>, HostError> {
    if store::get_kv::<_, Banner>(host, NS_STATE, BANNER_KEY)
        .await?
        .is_some()
    {
        store::del_kv(host, NS_STATE, BANNER_KEY).await?;
    }
    let Some(command) = text.trim().strip_prefix('/') else {
        return Ok(Some(text));
    };
    let (name, args) = command
        .split_once(char::is_whitespace)
        .map_or((command, ""), |(name, args)| (name, args.trim()));
    if name.is_empty() || name.contains('/') {
        return Ok(Some(text));
    }
    let root = sessions
        .iter()
        .find(|s| s.session.parent.is_none())
        .ok_or_else(|| HostError::new("no_root", "this room has no root session"))?;
    let res = run_command(host, &root.session.id, name, args).await?;
    let (banner, error) = match res {
        Some(RunCommandRes {
            found: true,
            error: Some(error),
            ..
        }) => (Some(error), true),
        Some(RunCommandRes {
            found: true,
            prompt: Some(prompt),
            ..
        }) => return Ok(Some(prompt)),
        Some(RunCommandRes {
            found: true,
            banner,
            ..
        }) => (banner, false),
        _ => return Ok(Some(text)),
    };
    if let Some(text) = banner {
        let banner = Banner {
            room_id: room_id.to_owned(),
            text,
            error,
        };
        store::put_kv(host, NS_STATE, BANNER_KEY, &banner).await?;
    }
    Ok(None)
}

async fn run_command<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    name: &str,
    args: &str,
) -> Result<Option<RunCommandRes>, HostError> {
    if name.eq_ignore_ascii_case("clear") {
        return rooms::clear_context(host, session_id).await.map(Some);
    }
    let request = RunCommandReq {
        session_id: session_id.to_owned(),
        name: name.to_owned(),
        args: args.to_owned(),
    };
    Ok(
        call_json::<_, _, RunCommandRes>(host, services::COMMANDS, "run", &request)
            .await
            .ok(),
    )
}

pub(crate) async fn dismiss<H: Host + ?Sized>(host: &H) -> Result<Value, HostError> {
    store::del_kv(host, NS_STATE, BANNER_KEY).await?;
    ui::emit_ui_updated(host, "room_banner").await;
    Ok(Value::Null)
}

pub(crate) async fn banner<H: Host + ?Sized>(host: &H, room_id: &str) -> Option<UiNode> {
    let stored: Banner = store::get_kv(host, NS_STATE, BANNER_KEY).await.ok()??;
    if stored.room_id != room_id {
        return None;
    }
    let (icon, tone, bg) = if stored.error {
        ("circle-alert", UiTone::Danger, SurfaceBg::DangerSoft)
    } else {
        ("info", UiTone::Muted, SurfaceBg::Card)
    };
    let dismiss = Action::new("dyna.rooms.banner-dismiss", SERVICE, ACTION_DISMISS_BANNER)
        .icon("x")
        .tooltip("Dismiss")
        .variant(ButtonVariant::Icon)
        .build();
    let message = nodes::row(
        8,
        vec![
            UiNode::Icon {
                name: icon.to_owned(),
                size: Some(14),
                tone,
                color: None,
            },
            nodes::text(stored.text, TextSize::Xs, UiTone::Default),
        ],
    );
    let card = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(10),
            padding_x: Some(14),
            padding_y: Some(6),
            radius: Some(10),
            bg: Some(bg),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![message, dismiss],
    );
    Some(nodes::boxed(
        NodeStyle {
            padding_x: Some(20),
            padding_y: Some(10),
            ..NodeStyle::default()
        },
        vec![card],
    ))
}
