use nacho_contracts::agent::{
    PreModelMessage, PreModelPayload, SystemPromptPayload, SystemPromptSection,
};
use serde_json::Value;

use crate::diff;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, TOPIC_SYSTEM_PROMPT};
use crate::models::{LinkEnvelope, StepAnswer};
use crate::store;

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let payload: SystemPromptPayload = decode(input)?;
    let is_probe = payload.sections.iter().any(|s| s.id == ID);
    if !is_probe {
        let _ = store::save_baseline(host, &payload.session_id, &compose(&payload)).await;
    }
    encode(&payload)
}

pub(crate) async fn on_pre_model<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: PreModelPayload = decode(input)?;
    let update = next_update(host, &payload.session_id, payload.turn_id, payload.step).await;
    if let Some(update) = update {
        payload.messages.push(hidden(update));
    }
    encode(&payload)
}

pub(crate) async fn link_pre_model<H: Host + ?Sized>(
    host: &H,
    envelope: &LinkEnvelope,
) -> Vec<PreModelMessage> {
    let payload = &envelope.payload;
    next_update(host, &envelope.session_id, payload.turn_id, payload.step)
        .await
        .map(|update| vec![hidden(update)])
        .unwrap_or_default()
}

async fn next_update<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
    step: u32,
) -> Option<String> {
    let last = store::load_last(host, session_id).await.ok().flatten();
    if let Some(last) = last.filter(|last| last.turn_id == turn_id && last.step == step) {
        return Some(last.update);
    }
    let current = assemble(host, session_id).await.ok()?;
    let stored = store::load_baseline(host, session_id).await.ok()?;
    let update = match &stored {
        Some(old) => diff::format_update(old, &current),
        None if current.is_empty() => None,
        None => Some(diff::replacement(&current)),
    };
    if stored.is_some() && update.is_none() {
        return None;
    }
    store::save_baseline(host, session_id, &current)
        .await
        .ok()?;
    let answer = update.clone().map(|update| StepAnswer {
        turn_id,
        step,
        update,
    });
    if let Some(answer) = answer {
        let _ = store::save_last(host, session_id, &answer).await;
    }
    update
}

fn hidden(content: String) -> PreModelMessage {
    PreModelMessage {
        content,
        images: Vec::new(),
        visible: false,
    }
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
    Ok(compose(&response))
}

fn compose(payload: &SystemPromptPayload) -> String {
    let base = payload.base.trim();
    let sections = join_sections(&payload.sections);
    match (base.is_empty(), sections.is_empty()) {
        (true, _) => sections,
        (_, true) => base.to_owned(),
        (false, false) => format!("{base}\n\n{sections}"),
    }
}

fn join_sections(sections: &[SystemPromptSection]) -> String {
    sections
        .iter()
        .map(|section| section.content.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
