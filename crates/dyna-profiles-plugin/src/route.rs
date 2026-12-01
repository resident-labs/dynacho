use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig};
use nacho_contracts::model_catalog::{CatalogLookupReq, CatalogLookupRes};
use nacho_contracts::providers::ResolveModelRes;
use nacho_contracts::services;
use serde_json::json;

use crate::edit::require;
use crate::host::{Host, HostError, call_json, decode};
use crate::manifest::{POOL_SERVICE, ROOMS_SERVICE, SERVICE};
use crate::models::{LinkEnvelope, Profile, ResolveRes, RoomsSession, Route};
use crate::store;

pub(crate) async fn resolve<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<ResolveRes, HostError> {
    let profile = require(host, name.trim()).await?;
    let (supports_vision, context_window) = match profile.route {
        Route::Accounts => catalog_caps(host, &profile).await,
        Route::ApiKey => {
            let resolved = provider_config(host, &profile).await?;
            (Some(resolved.supports_vision), resolved.context_window)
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
    let own = session.profile.trim();
    let name = if own.is_empty() {
        store::get_room_default(host, &session.room_id).await?
    } else {
        Some(own.to_owned())
    };
    let Some(name) = name else {
        return Err(HostError::new(
            "no_profile",
            format!(
                "session {session_id} has no profile, and neither its room nor the host has a default; pick one in the session's About panel, or set a default in Settings > Profiles"
            ),
        ));
    };
    store::get_profile(host, &name).await?.ok_or_else(|| {
        HostError::new(
            "profile_not_found",
            format!(
                "session {session_id} runs on profile '{name}', which does not exist; pick another in the session's About panel"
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
    let config = ModelConfig {
        provider: POOL_SERVICE.to_owned(),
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
