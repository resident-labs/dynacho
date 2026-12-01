use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use serde_json::Value;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, SYSTEM_PROMPT_PRIORITY};
use crate::models::Profile;
use crate::store;

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(input)?;
    let profiles = store::list_profiles(host).await?;
    if !profiles.is_empty() {
        let lines: Vec<String> = profiles.iter().map(profile_line).collect();
        payload.sections.push(SystemPromptSection {
            id: ID.to_owned(),
            priority: SYSTEM_PROMPT_PRIORITY,
            content: format!("<dyna_profiles>\n{}\n</dyna_profiles>", lines.join("\n")),
        });
    }
    encode(&payload)
}

pub(crate) fn profile_line(profile: &Profile) -> String {
    let r = profile.ratings;
    let mut line = format!(
        "{}: taste {}, diagnostics {}, intelligence {}, cost {}",
        profile.name, r.taste, r.diagnostics, r.intelligence, r.cost
    );
    if let Some(cap) = profile.max_concurrent {
        line.push_str(&format!("; max concurrent {cap}"));
    }
    if !profile.description.is_empty() {
        line.push_str(&format!("; {}", profile.description));
    }
    line
}
