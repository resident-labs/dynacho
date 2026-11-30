use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use serde_json::{Value, json};

use crate::diff;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, TOPIC_SYSTEM_PROMPT};
use crate::models::PreModelPayload;
use crate::store;

const MAX_UPDATE_ATTEMPTS: usize = 4;

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let payload: SystemPromptPayload = decode(input)?;
    let is_probe = payload.sections.iter().any(|s| s.plugin_id == ID);
    if !is_probe {
        let text = join_sections(&payload.sections);
        let _ = store::overwrite_baseline(host, &payload.session_id, &text).await;
    }
    encode(&payload)
}

pub(crate) async fn on_pre_model<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: PreModelPayload = decode(input)?;
    if payload.is_before_step()
        && let Some(update) = next_update(host, &payload.session_id).await
    {
        payload
            .append
            .push(json!({ "content": update, "visible": false }));
    }
    encode(&payload)
}

async fn next_update<H: Host + ?Sized>(host: &H, session_id: &str) -> Option<String> {
    for _ in 0..MAX_UPDATE_ATTEMPTS {
        let current = assemble(host, session_id).await.ok()?;
        let (stored, version) = store::load_baseline(host, session_id).await.ok()?;
        let update = stored
            .as_deref()
            .and_then(|old| diff::format_update(old, &current));
        if stored.is_some() && update.is_none() {
            return None;
        }
        if store::put_baseline(host, session_id, &current, version)
            .await
            .ok()?
        {
            return update;
        }
    }
    None
}

async fn assemble<H: Host + ?Sized>(host: &H, session_id: &str) -> Result<String, HostError> {
    let request = SystemPromptPayload {
        session_id: session_id.to_owned(),
        sections: vec![SystemPromptSection {
            plugin_id: ID.to_owned(),
            text: String::new(),
        }],
    };
    let output = host
        .emit_intercept(TOPIC_SYSTEM_PROMPT, encode(&request)?)
        .await?;
    let response: SystemPromptPayload = decode(output)?;
    Ok(join_sections(&response.sections))
}

fn join_sections(sections: &[SystemPromptSection]) -> String {
    sections
        .iter()
        .map(|section| section.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
