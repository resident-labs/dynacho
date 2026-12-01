use dyna_room::types::SessionState;
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::providers::ProviderStateRes;
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_json};
use crate::profile::PROFILES_SERVICE;
use crate::store::{self, NS_META, NS_TREE, get_kv, get_room_ids, put_kv, room_key};

pub(crate) const MIGRATED_PROFILE: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    Accounts(&'static str),
    ApiKey(String),
    Skip(String),
}

pub(crate) const MIGRATED_KEY: &str = "meta:profiles_migrated";

#[derive(Debug, Deserialize)]
struct ListRes {
    #[serde(default)]
    profiles: Vec<NamedProfile>,
}

#[derive(Debug, Deserialize)]
struct HostDefaultRes {
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NamedProfile {
    name: String,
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
    if !custom_url && stock_presets.contains(&config.provider) {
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
    if let Err(err) = adopt_host_default(host).await {
        host.log(
            "warn",
            &format!("host default not set: {}: {}", err.code, err.message),
        );
    }
    if let Ok(Some(true)) = get_kv::<_, bool>(host, NS_META, MIGRATED_KEY).await {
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
    let created = call_json::<_, _, Value>(
        host,
        PROFILES_SERVICE,
        "create",
        &json!({ "profile": profile }),
    )
    .await;
    if let Err(err) = created
        && err.code != "profile_exists"
    {
        return Err(err);
    }
    adopt_host_default(host).await?;
    let listed: ListRes = call_json(host, PROFILES_SERVICE, "list", &json!({})).await?;
    let known: Vec<String> = listed.profiles.into_iter().map(|p| p.name).collect();
    for room_id in get_room_ids(host).await? {
        unpin_sessions(state, host, &room_id, &known).await?;
    }
    put_kv(host, NS_META, MIGRATED_KEY, &true).await
}

async fn adopt_host_default<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let current: HostDefaultRes =
        call_json(host, PROFILES_SERVICE, "get_host_default", &json!({})).await?;
    if current.profile.is_some() {
        return Ok(());
    }
    let found = call_json::<_, _, Value>(
        host,
        PROFILES_SERVICE,
        "get",
        &json!({ "name": MIGRATED_PROFILE }),
    )
    .await;
    if let Err(err) = found {
        return if err.code == "profile_not_found" {
            Ok(())
        } else {
            Err(err)
        };
    }
    call_json::<_, _, Value>(
        host,
        PROFILES_SERVICE,
        "set_host_default",
        &json!({ "profile": MIGRATED_PROFILE }),
    )
    .await
    .map(drop)
}

async fn unpin_sessions<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    known: &[String],
) -> Result<(), HostError> {
    let _room = state.gate(&room_key(room_id)).hold_owned().await;
    let Some(mut tree) = store::get_tree(host, room_id).await? else {
        return Ok(());
    };
    for rec in tree.sessions.values_mut() {
        if rec.state != SessionState::Closed && !known.contains(&rec.profile) {
            rec.profile.clear();
        }
    }
    put_kv(host, NS_TREE, &room_key(room_id), &tree).await
}
