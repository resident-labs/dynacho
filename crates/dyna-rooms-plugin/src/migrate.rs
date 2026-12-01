use dyna_room::types::SessionState;
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::providers::ProviderStateRes;
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_json};
use crate::profile::PROFILES_SERVICE;
use crate::store::{self, NS_TREE, get_room_ids, put_kv, room_key};

pub(crate) const MIGRATED_PROFILE: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    Accounts(&'static str),
    ApiKey(String),
    Skip(String),
}

#[derive(Debug, Deserialize)]
struct ListRes {
    #[serde(default)]
    profiles: Vec<Value>,
}

pub(crate) fn plan(config: &ModelConfig, stock_presets: &[String]) -> Plan {
    let model = config.model.to_ascii_lowercase();
    if model.contains("claude") {
        return Plan::Accounts("anthropic");
    }
    let gpt = ["gpt-", "o3", "o4"].iter().any(|p| model.starts_with(p)) || model.contains("codex");
    if gpt {
        return Plan::Accounts("openai");
    }
    let custom_url = config
        .base_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty());
    if !custom_url && stock_presets.iter().any(|id| *id == config.provider) {
        return Plan::ApiKey(config.provider.clone());
    }
    Plan::Skip(format!(
        "rooms.model_config ({} / {}) is neither a Claude or GPT model nor a stock provider without a custom base_url",
        config.provider, config.model
    ))
}

pub(crate) async fn run<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    let Some(config) = state.config.model_config.as_ref() else {
        return;
    };
    let Ok(existing) = call_json::<_, _, ListRes>(host, PROFILES_SERVICE, "list", &json!({})).await
    else {
        host.log(
            "warn",
            "profile migration skipped: dyna.profiles is not reachable",
        );
        return;
    };
    if !existing.profiles.is_empty() {
        return;
    }
    let presets = stock_presets(host).await;
    let route = match plan(config, &presets) {
        Plan::Accounts(provider) => ("accounts", provider.to_owned()),
        Plan::ApiKey(provider) => ("api_key", provider),
        Plan::Skip(reason) => {
            host.log("warn", &format!("profile migration skipped: {reason}; root makes a profile with the profile tool"));
            return;
        }
    };
    if let Err(err) = apply(state, host, config, route).await {
        host.log(
            "warn",
            &format!("profile migration failed: {}: {}", err.code, err.message),
        );
    }
}

async fn stock_presets<H: Host + ?Sized>(host: &H) -> Vec<String> {
    call_json::<_, _, ProviderStateRes>(host, services::PROVIDERS, "get_state", &Value::Null)
        .await
        .map(|state| state.providers.into_iter().map(|p| p.id).collect())
        .unwrap_or_default()
}

async fn apply<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    config: &ModelConfig,
    route: (&str, String),
) -> Result<(), HostError> {
    let (route, provider) = route;
    let profile = json!({
        "name": MIGRATED_PROFILE,
        "provider": provider,
        "route": route,
        "model": config.model,
        "thinking": config.reasoning_effort,
        "description": "Made from the host's former rooms model_config.",
    });
    call_json::<_, _, Value>(
        host,
        PROFILES_SERVICE,
        "create",
        &json!({ "profile": profile }),
    )
    .await?;
    for room_id in get_room_ids(host).await? {
        call_json::<_, _, Value>(
            host,
            PROFILES_SERVICE,
            "set_room_default",
            &json!({ "room_id": room_id, "profile": MIGRATED_PROFILE }),
        )
        .await?;
        assign_room(state, host, &room_id).await?;
    }
    Ok(())
}

async fn assign_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
) -> Result<(), HostError> {
    let _room = state.gate(&room_key(room_id)).hold_owned().await;
    let Some(mut tree) = store::get_tree(host, room_id).await? else {
        return Ok(());
    };
    for rec in tree.sessions.values_mut() {
        if rec.state != SessionState::Closed {
            MIGRATED_PROFILE.clone_into(&mut rec.profile);
        }
    }
    put_kv(host, NS_TREE, &room_key(room_id), &tree).await
}
