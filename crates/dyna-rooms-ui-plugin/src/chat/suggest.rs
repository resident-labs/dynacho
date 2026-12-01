use nacho_contracts::commands::ListCommandsRes;
use nacho_contracts::services;
use nacho_contracts::ui::{SuggestGroup, Suggestion};
use serde_json::json;

use crate::host::{Host, call_json};

pub(crate) async fn command_suggestions<H: Host + ?Sized>(host: &H) -> Vec<SuggestGroup> {
    let Ok(listed) =
        call_json::<_, _, ListCommandsRes>(host, services::COMMANDS, "list", &json!({})).await
    else {
        return Vec::new();
    };
    if listed.commands.is_empty() {
        return Vec::new();
    }
    let items = listed
        .commands
        .into_iter()
        .map(|command| Suggestion {
            insert: format!("/{} ", command.name),
            detail: Some(command.description).filter(|text| !text.is_empty()),
            label: command.name,
        })
        .collect();
    vec![SuggestGroup {
        trigger: '/',
        items,
    }]
}
