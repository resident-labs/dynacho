use nacho_contracts::agent::{
    PreModelMessage, PreModelPayload, SystemPromptPayload, SystemPromptSection,
};
use serde_json::Value;

use crate::diff;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, TOPIC_SYSTEM_PROMPT};
use crate::store;

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let payload: SystemPromptPayload = decode(input)?;
    let is_probe = payload.sections.iter().any(|s| s.id == ID);
    if !is_probe {
        let text = join_sections(&payload.sections);
        let _ = store::save_baseline(host, &payload.session_id, &text).await;
    }
    encode(&payload)
}

pub(crate) async fn on_pre_model<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: PreModelPayload = decode(input)?;
    if let Some(update) = next_update(host, &payload.session_id).await {
        payload.messages.push(PreModelMessage {
            content: update,
            images: Vec::new(),
            visible: false,
        });
    }
    encode(&payload)
}

async fn next_update<H: Host + ?Sized>(host: &H, session_id: &str) -> Option<String> {
    let current = assemble(host, session_id).await.ok()?;
    let stored = store::load_baseline(host, session_id).await.ok()?;
    let update = stored
        .as_deref()
        .and_then(|old| diff::format_update(old, &current));
    if stored.is_some() && update.is_none() {
        return None;
    }
    store::save_baseline(host, session_id, &current).await.ok()?;
    update
}

async fn assemble<H: Host + ?Sized>(host: &H, session_id: &str) -> Result<String, HostError> {
    let request = SystemPromptPayload {
        session_id: session_id.to_owned(),
        base: String::new(),
        sections: vec![SystemPromptSection {
            id: ID.to_owned(),
            priority: 0,
            content: String::new(),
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
        .map(|section| section.content.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
