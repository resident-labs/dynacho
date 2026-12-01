use nacho_contracts::commands::{CommandDef, CommandOutcome, RegisterCommandReq, RunCommandReq};
use nacho_contracts::services;
use serde_json::json;

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_void};
use crate::manifest::{ID, SERVICE};
use crate::room_settings::{self, SetPausedReq};
use crate::store;

const COMMANDS: [(&str, &str); 1] = [("pause", "Pause this room: its sessions stop waking")];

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
