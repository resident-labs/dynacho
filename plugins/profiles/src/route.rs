use dyna_accounts_contracts::{
    AccountProvider, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes, ProviderCapability,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig};
use nacho_contracts::model_catalog::{CatalogLookupReq, CatalogLookupRes};
use nacho_contracts::providers::ResolveModelRes;
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::edit::require;
use crate::host::{Host, HostError, call_json, decode};
use crate::manifest::{POOL_SERVICE, ROOMS_SERVICE, SERVICE};
use crate::models::{LinkEnvelope, Profile, ResolveRes, RoomsSession, Route};
use crate::store;

pub(crate) async fn list_account_providers<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<AccountProvider>, HostError> {
    match call_json::<_, _, ListAccountProvidersRes>(
        host,
        POOL_SERVICE,
        LIST_ACCOUNT_PROVIDERS,
        &Value::Null,
    )
    .await
    {
        Ok(res) => Ok(res.providers),
        Err(err) if err.code == "service_not_found" => Ok(default_account_providers()),
        Err(err) => Err(err),
    }
}

fn default_account_providers() -> Vec<AccountProvider> {
    [
        ("anthropic", "Claude", "sparkles"),
        ("openai", "ChatGPT", "message-circle"),
        ("opencode-go", "OpenCode Go", "sparkles"),
    ]
    .into_iter()
    .map(|(id, name, icon)| AccountProvider {
        id: id.to_owned(),
        name: name.to_owned(),
        icon: icon.to_owned(),
        service: POOL_SERVICE.to_owned(),
        runtime_id: None,
        capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
    })
    .collect()
}

async fn account_runtime_id<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
) -> Result<Option<String>, HostError> {
    let providers = list_account_providers(host).await?;
    Ok(providers
        .into_iter()
        .find(|p| p.id == provider_id)
        .and_then(|p| p.runtime_id)
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty()))
}

pub(crate) async fn resolve<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<ResolveRes, HostError> {
    let profile = require(host, name.trim()).await?;
    let (supports_vision, context_window, runtime_id) = match profile.route {
        Route::Accounts => {
            let runtime_id = account_runtime_id(host, &profile.provider).await?;
            let (vision, window) = catalog_caps(host, &profile).await;
            (vision, window, runtime_id)
        }
        Route::ApiKey => {
            let resolved = provider_config(host, &profile).await?;
            (Some(resolved.supports_vision), resolved.context_window, None)
        }
    };
    Ok(ResolveRes {
        model_config: ModelConfig {
            provider: SERVICE.to_owned(),
            model: profile.name,
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: profile.thinking,
        },
        supports_vision,
        context_window,
        runtime_id,
    })
}

async fn catalog_caps<H: Host + ?Sized>(
    host: &H,
    profile: &Profile,
) -> (Option<bool>, Option<u32>) {
    let req = CatalogLookupReq {
        provider_id: profile.provider.clone(),
        model: profile.model.clone(),
        base_url: None,
    };
    let caps = call_json::<_, _, CatalogLookupRes>(host, services::MODEL_CATALOG, "lookup", &req)
        .await
        .ok()
        .and_then(|res| res.capabilities);
    match caps {
        Some(caps) => (caps.vision, caps.context_window),
        None => (None, None),
    }
}

async fn provider_config<H: Host + ?Sized>(
    host: &H,
    profile: &Profile,
) -> Result<ResolveModelRes, HostError> {
    let req = json!({
        "provider_id": profile.provider,
        "model": profile.model,
        "reasoning_effort": profile.thinking,
    });
    let resolved: ResolveModelRes =
        call_json(host, services::PROVIDERS, "resolve_model", &req).await?;
    if !resolved.ready {
        return Err(HostError::new(
            "provider_not_ready",
            format!(
                "profile '{}' runs on the {} API, which has no key yet; add one in Settings > Accounts > API providers",
                profile.name, profile.provider
            ),
        ));
    }
    Ok(resolved)
}

pub(crate) async fn complete<H: Host + ?Sized>(
    host: &H,
    req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    let session_id = req
        .stream_session_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            HostError::new(
                "no_session",
                "a model call through dyna.profiles names its session in stream_session_id",
            )
        })?;
    let session = load_session(host, &session_id).await?;
    let profile = session_profile(host, &session_id, &session).await?;
    dispatch(host, &profile, req).await
}

pub(crate) async fn link_complete<H: Host + ?Sized>(
    host: &H,
    env: LinkEnvelope,
) -> Result<CompleteRes, HostError> {
    let mut req: CompleteReq = decode(env.payload)?;
    let session = load_session(host, &env.session_id).await?;
    if session.room_id != env.room_id {
        return Err(HostError::new(
            "unauthorized",
            "the session is not in the room its link token names",
        ));
    }
    let profile = session_profile(host, &env.session_id, &session).await?;
    req.stream_session_id = Some(env.session_id);
    dispatch(host, &profile, req).await
}

async fn load_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<RoomsSession, HostError> {
    call_json(
        host,
        ROOMS_SERVICE,
        "get_session",
        &json!({ "session_id": session_id }),
    )
    .await
}

async fn session_profile<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    session: &RoomsSession,
) -> Result<Profile, HostError> {
    let name = session.profile.trim();
    if name.is_empty() {
        return Err(HostError::new(
            "no_profile",
            format!(
                "session {session_id} has no profile; set one with the session tool's set_profile"
            ),
        ));
    }
    store::get_profile(host, name).await?.ok_or_else(|| {
        HostError::new(
            "profile_not_found",
            format!(
                "session {session_id} runs on profile '{name}', which does not exist; set another with the session tool's set_profile"
            ),
        )
    })
}

async fn dispatch<H: Host + ?Sized>(
    host: &H,
    profile: &Profile,
    req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    let max_tokens = req.config.max_tokens;
    if profile.route == Route::ApiKey {
        return complete_with_key(host, profile, req).await;
    }
    if let Some(runtime_id) = account_runtime_id(host, &profile.provider).await? {
        return Err(HostError::new(
            "runtime_profile",
            format!(
                "profile '{}' runs on runtime '{runtime_id}', not through model completion",
                profile.name
            ),
        ));
    }
    let config = ModelConfig {
        provider: profile.provider.clone(),
        model: profile.model.clone(),
        base_url: None,
        api_key: None,
        max_tokens,
        reasoning_effort: profile.thinking,
    };
    let forwarded = CompleteReq { config, ..req };
    call_json(host, POOL_SERVICE, "complete", &forwarded).await
}

async fn complete_with_key<H: Host + ?Sized>(
    host: &H,
    profile: &Profile,
    req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    let resolved = provider_config(host, profile).await?;
    let key = resolved
        .config
        .api_key
        .clone()
        .filter(|key| !key.is_empty());
    let config = ModelConfig {
        max_tokens: req.config.max_tokens,
        ..resolved.config
    };
    let forwarded = CompleteReq { config, ..req };
    call_json(host, services::LLM, "complete", &forwarded)
        .await
        .map_err(|err| match key.as_deref() {
            Some(key) => HostError::new(
                err.code.replace(key, "***"),
                err.message.replace(key, "***"),
            ),
            None => err,
        })
}
