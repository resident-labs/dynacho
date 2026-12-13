use dyna_session_contracts::{PromptUpdated, TOPIC_PROMPT_UPDATED};
use nacho_contracts::agent::{
    PreModelMessage, PreModelPayload, SystemPromptPayload, SystemPromptSection,
};
use serde_json::Value;

use crate::diff;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, TOPIC_SYSTEM_PROMPT};
use crate::models::StepAnswer;
use crate::store;

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let payload: SystemPromptPayload = decode(input)?;
    let is_probe = payload.sections.iter().any(|s| s.id == ID);
    if !is_probe {
        let _ = store::save_baseline(host, &payload.session_id, &render_prompt(&payload)).await;
    }
    encode(&payload)
}

pub(crate) async fn on_pre_model<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: PreModelPayload = decode(input)?;
    if payload.step != 0 {
        return encode(&payload);
    }
    let update = next_update(host, &payload.session_id, payload.turn_id, payload.step).await;
    if let Some((update, fresh)) = update {
        payload.messages.push(hidden(update));
        if fresh {
            signal_update(host, &payload.session_id).await;
        }
    }
    encode(&payload)
}

async fn next_update<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
    step: u32,
) -> Option<(String, bool)> {
    let last = store::load_last(host, session_id).await.ok().flatten();
    if let Some(last) = last.filter(|last| last.turn_id == turn_id && last.step == step) {
        return Some((last.update, false));
    }
    let current = probe_prompt(host, session_id).await.ok()?;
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
    update.map(|update| (update, true))
}

async fn signal_update<H: Host + ?Sized>(host: &H, session_id: &str) {
    let Ok(event) = encode(&PromptUpdated {
        session_id: session_id.to_owned(),
    }) else {
        return;
    };
    let _ = host.emit_intercept(TOPIC_PROMPT_UPDATED, event).await;
}

fn hidden(content: String) -> PreModelMessage {
    PreModelMessage {
        continuation: Default::default(),
        content,
        images: Vec::new(),
        attachments: Vec::new(),
        visible: false,
        expire_on_compact: true,
    }
}

async fn probe_prompt<H: Host + ?Sized>(host: &H, session_id: &str) -> Result<String, HostError> {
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
    Ok(render_prompt(&response))
}

fn render_prompt(payload: &SystemPromptPayload) -> String {
    let mut sections: Vec<&SystemPromptSection> = payload.sections.iter().collect();
    sections.sort_by_key(|section| section.priority);
    let mut parts = Vec::new();
    let base = payload.base.trim();
    if !base.is_empty() {
        parts.push(base);
    }
    for section in sections {
        let text = section.content.trim();
        if !text.is_empty() {
            parts.push(text);
        }
    }
    parts.join("\n\n")
}
