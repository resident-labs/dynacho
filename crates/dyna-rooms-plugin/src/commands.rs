use nacho_contracts::commands::{
    CommandDef, CommandOutcome, RegisterCommandReq, RunCommandReq, RunCommandRes,
};
use nacho_contracts::services;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::chat::nodes::{self, Action};
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{ID, SERVICE};
use crate::ops;
use crate::room_settings::{self, SetPausedReq};
use crate::store::{self, NS_META};
use crate::ui;

const BANNER_KEY: &str = "ui_room_banner";
pub(crate) const ACTION_DISMISS_BANNER: &str = "rooms.dismiss_banner";

const COMMANDS: [(&str, &str); 1] = [("pause", "Pause this room: its sessions stop waking")];

#[derive(Serialize, Deserialize)]
struct Banner {
    room_id: String,
    text: String,
    error: bool,
}

pub(crate) async fn register<H: Host + ?Sized>(host: &H) {
    for (name, description) in COMMANDS {
        let req = RegisterCommandReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def: CommandDef {
                name: name.to_owned(),
                description: description.to_owned(),
            },
        };
        let _ = call_void(host, services::COMMANDS, "register_command", &req).await;
    }
}

pub(crate) async fn unregister<H: Host + ?Sized>(host: &H) {
    let req = json!({ "plugin_id": ID });
    let _ = call_void(host, services::COMMANDS, "unregister_plugin", &req).await;
}

pub(crate) async fn run_command<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: RunCommandReq,
) -> Result<CommandOutcome, HostError> {
    if req.name != "pause" {
        return Err(HostError::new(
            "unknown_command",
            format!("unknown command /{}", req.name),
        ));
    }
    let Some(room_id) = store::get_session_room(host, &req.session_id).await? else {
        return Err(HostError::new("no_room", "this session is in no room"));
    };
    let paused = SetPausedReq {
        room_id,
        paused: true,
    };
    room_settings::set_paused(state, host, paused).await?;
    Ok(CommandOutcome::default())
}

pub(crate) async fn from_composer<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    text: String,
) -> Result<Option<String>, HostError> {
    if store::get_kv::<_, Banner>(host, NS_META, BANNER_KEY)
        .await?
        .is_some()
    {
        store::del_kv(host, NS_META, BANNER_KEY).await?;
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
    let request = RunCommandReq {
        session_id: ops::get_room(host, room_id).await?.root_session_id,
        name: name.to_owned(),
        args: args.to_owned(),
    };
    let res = call_json::<_, _, RunCommandRes>(host, services::COMMANDS, "run", &request).await;
    let (banner, error) = match res {
        Ok(RunCommandRes {
            found: true,
            error: Some(error),
            ..
        }) => (Some(error), true),
        Ok(RunCommandRes {
            found: true,
            prompt: Some(prompt),
            ..
        }) => return Ok(Some(prompt)),
        Ok(RunCommandRes {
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
        store::put_kv(host, NS_META, BANNER_KEY, &banner).await?;
    }
    Ok(None)
}

pub(crate) async fn dismiss<H: Host + ?Sized>(host: &H) -> Result<Value, HostError> {
    store::del_kv(host, NS_META, BANNER_KEY).await?;
    ui::emit_ui_updated(host, "room_banner").await;
    Ok(Value::Null)
}

pub(crate) async fn banner<H: Host + ?Sized>(host: &H, room_id: &str) -> Option<UiNode> {
    let stored: Banner = store::get_kv(host, NS_META, BANNER_KEY).await.ok()??;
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
