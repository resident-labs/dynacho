use std::collections::HashMap;
use std::sync::Mutex;

use dyna_accounts_contracts::{
    AccountProvider, LIST_ACCOUNT_PROVIDERS, LIST_MODELS, ListAccountProvidersRes, ListModelsReq,
    ListModelsRes, ModelOption, ProviderCapability,
};
use dyna_session_contracts::{
    ApiProfileBinding, GetNodeReq, METHOD_GET_NODE, ResolveProfileRes, SESSION_TREE,
    SessionTreeNode, TOPIC_TOOL_DECLARATIONS, ToolDeclarations,
};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig};
use nacho_contracts::model_catalog::{CatalogLookupReq, CatalogLookupRes};
use nacho_contracts::providers::non_default_account_id;
use nacho_contracts::services;
use serde_json::Value;

use crate::edit::require;
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ACCOUNTS_SERVICE, SERVICE};
use crate::models::{LinkEnvelope, Profile};
use crate::{staged, store};

pub(crate) async fn list_account_providers<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<AccountProvider>, HostError> {
    match call_json::<_, _, ListAccountProvidersRes>(
        host,
        ACCOUNTS_SERVICE,
        LIST_ACCOUNT_PROVIDERS,
        &Value::Null,
    )
    .await
    {
        Ok(res) => Ok(res.providers),
        Err(err) if err.code == "service_not_found" => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn list_models<H: Host + ?Sized>(host: &H, provider_id: &str) -> Vec<ModelOption> {
    let req = ListModelsReq {
        provider_id: provider_id.to_owned(),
    };
    call_json::<_, _, ListModelsRes>(host, ACCOUNTS_SERVICE, LIST_MODELS, &req)
        .await
        .map(|res| res.models)
        .unwrap_or_default()
}

async fn require_account_provider<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
) -> Result<AccountProvider, HostError> {
    list_account_providers(host)
        .await?
        .into_iter()
        .find(|provider| provider.id == provider_id)
        .ok_or_else(|| {
            HostError::new(
                "provider_not_found",
                format!("Provider '{provider_id}' is not registered. Check Settings > Accounts."),
            )
        })
}

pub(crate) fn supports_codemode_only(provider: &AccountProvider) -> bool {
    let has_runtime = provider
        .runtime_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|id| !id.is_empty());
    if has_runtime {
        provider
            .capabilities
            .contains(&ProviderCapability::CliCodemodeOnly)
    } else {
        !provider.service.trim().is_empty()
    }
}

pub(crate) async fn default_codemode_only<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
) -> Result<bool, HostError> {
    let provider_id = provider_id.trim();
    let providers = list_account_providers(host).await?;
    Ok(providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .is_some_and(supports_codemode_only))
}

pub(crate) async fn runtime_id<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<Option<String>, HostError> {
    let profile = require(host, name.trim()).await?;
    let provider = require_account_provider(host, &profile.provider).await?;
    Ok(provider
        .runtime_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty()))
}

pub(crate) async fn resolve<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<ResolveProfileRes, HostError> {
    let profile = require(host, name.trim()).await?;
    let provider = require_account_provider(host, &profile.provider).await?;
    let runtime_id = provider
        .runtime_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    let (supports_vision, catalog_window) = catalog_caps(host, &profile).await;
    let context_window = match (catalog_window, profile.context_budget) {
        (Some(window), Some(budget)) => Some(window.min(budget)),
        (window, budget) => window.or(budget),
    };
    let acp_codemode_only = if profile.codemode_only && runtime_id.is_some() {
        if !provider
            .capabilities
            .contains(&ProviderCapability::CliCodemodeOnly)
        {
            return Err(HostError::new(
                "codemode_unsupported_provider",
                format!(
                    "Provider '{}' does not support codemode-only mode.",
                    profile.provider
                ),
            ));
        }
        true
    } else {
        false
    };
    let (provider, model, api_binding) = if runtime_id.is_some() {
        (profile.provider, profile.model, None)
    } else {
        (
            SERVICE.to_owned(),
            profile.name,
            Some(ApiProfileBinding {
                provider_id: profile.provider,
                model: profile.model,
                reasoning_effort: profile.thinking,
                codemode_only: profile.codemode_only,
            }),
        )
    };
    Ok(ResolveProfileRes {
        model_config: ModelConfig {
            provider,
            model,
            base_url: None,
            api_key: None,
            account_id: None,
            max_tokens: None,
            reasoning_effort: profile.thinking,
        },
        supports_vision,
        context_window,
        acp_codemode_only,
        runtime_id,
        api_binding,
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

pub(crate) async fn complete<H: Host + ?Sized>(
    host: &H,
    mut req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    if staged::is_alias(&req.config.model) {
        return staged::complete(host, req).await;
    }
    let profile = if let Some(session_id) = req.stream_session_id.as_deref() {
        if session_id.trim().is_empty() {
            return Err(HostError::new(
                "no_session",
                "a model call through dyna.profiles names its session in stream_session_id",
            ));
        }
        match load_session(host, session_id).await {
            Ok(session) => session_profile(host, session_id, &session).await?,
            Err(err) if is_unregistered_session(&err) && !req.config.model.trim().is_empty() => {
                require(host, req.config.model.trim()).await?
            }
            Err(err) => return Err(err),
        }
    } else {
        let account_id =
            non_default_account_id(req.config.account_id.as_deref()).ok_or_else(|| {
                HostError::new(
                    "missing_pinned_account",
                    "a completion without stream_session_id requires a pinned account_id",
                )
            })?;
        req.config.account_id = Some(account_id);
        require(host, req.config.model.trim()).await?
    };
    dispatch(host, &profile, req).await
}

fn is_unregistered_session(err: &HostError) -> bool {
    matches!(
        err.code.as_str(),
        "not_found" | "session_not_found" | "service_not_found"
    ) || err.message.contains("not registered in any room")
}

pub(crate) async fn link_complete<H: Host + ?Sized>(
    host: &H,
    env: LinkEnvelope,
) -> Result<CompleteRes, HostError> {
    let mut req: CompleteReq = decode(env.payload)?;
    let session = load_session(host, &env.session_id).await?;
    if session.scope_id != env.room_id {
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
) -> Result<SessionTreeNode, HostError> {
    call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await
}

async fn session_profile<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    session: &SessionTreeNode,
) -> Result<Profile, HostError> {
    let name = session.profile.as_deref().map(str::trim).unwrap_or("");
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

pub(crate) async fn completion_service<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
) -> Result<String, HostError> {
    let provider = require_account_provider(host, provider_id).await?;
    if let Some(runtime_id) = provider
        .runtime_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Err(HostError::new(
            "runtime_profile",
            format!(
                "Provider '{provider_id}' runs on runtime '{runtime_id}', not through model completion"
            ),
        ));
    }
    let target_service = provider.service.trim();
    if target_service.is_empty() {
        return Err(HostError::new(
            "provider_not_found",
            format!(
                "Provider '{provider_id}' has no completion service. Check Settings > Accounts."
            ),
        ));
    }
    Ok(target_service.to_owned())
}

async fn dispatch<H: Host + ?Sized>(
    host: &H,
    profile: &Profile,
    req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    if profile.codemode_only {
        return Err(HostError::new(
            "codemode_requires_staged_turn",
            "Codemode-only profiles must run through a staged API turn.",
        ));
    }
    let target_service = completion_service(host, &profile.provider).await?;
    let config = ModelConfig {
        provider: profile.provider.clone(),
        model: profile.model.clone(),
        base_url: None,
        api_key: None,
        account_id: req.config.account_id.clone(),
        max_tokens: req.config.max_tokens,
        reasoning_effort: profile.thinking,
    };
    forward_complete(host, &target_service, CompleteReq { config, ..req }, None).await
}

pub(crate) async fn forward_complete<H: Host + ?Sized>(
    host: &H,
    target_service: &str,
    mut req: CompleteReq,
    direct_tool: Option<&str>,
) -> Result<CompleteRes, HostError> {
    if let Some(tool) = direct_tool {
        return forward_narrow_complete(host, target_service, req, tool).await;
    }
    if let Some(session_id) = req.stream_session_id.as_ref()
        && !req.tools.is_empty()
    {
        let declarations = ToolDeclarations {
            session_id: session_id.clone(),
            tools: std::mem::take(&mut req.tools),
            boxed_tool: None,
        };
        let output = host
            .emit_intercept(TOPIC_TOOL_DECLARATIONS, encode(&declarations)?)
            .await?;
        req.tools = decode::<ToolDeclarations>(output)?.tools;
    }
    call_json(host, target_service, "complete", &req).await
}

async fn forward_narrow_complete<H: Host + ?Sized>(
    host: &H,
    target_service: &str,
    mut req: CompleteReq,
    tool: &str,
) -> Result<CompleteRes, HostError> {
    let Some(session_id) = req.stream_session_id.as_ref() else {
        if !req.tools.is_empty() {
            return Err(HostError::new(
                "tool_not_declared",
                "A codemode-only completion without stream_session_id cannot declare tools.",
            ));
        }
        let response: CompleteRes = call_json(host, target_service, "complete", &req).await?;
        if !response.tool_calls.is_empty() {
            return Err(HostError::new(
                "tool_not_declared",
                "The model requested a tool that was not declared for this turn.",
            ));
        }
        return Ok(response);
    };
    let declarations = ToolDeclarations {
        session_id: session_id.clone(),
        tools: std::mem::take(&mut req.tools),
        boxed_tool: None,
    };
    let output = host
        .emit_intercept(TOPIC_TOOL_DECLARATIONS, encode(&declarations)?)
        .await?;
    let decoded: ToolDeclarations = decode(output)?;
    if decoded.session_id != *session_id || decoded.boxed_tool.as_deref() != Some(tool) {
        return Err(HostError::new(
            "tool_unavailable",
            "The admitted direct tool is not available as an enriched declaration for this session.",
        ));
    }
    req.tools = decoded
        .tools
        .into_iter()
        .filter(|def| def.name == tool)
        .collect();
    if req.tools.len() != 1 {
        return Err(HostError::new(
            "tool_unavailable",
            "The admitted direct tool is not available as a single declaration.",
        ));
    }
    let response: CompleteRes = call_json(host, target_service, "complete", &req).await?;
    if response.tool_calls.iter().any(|call| call.name != tool) {
        return Err(HostError::new(
            "tool_not_declared",
            "The model requested a tool that was not declared for this turn.",
        ));
    }
    Ok(response)
}

pub(crate) async fn on_pre_turn<H: Host + ?Sized>(
    host: &H,
    pending: &Mutex<HashMap<(String, u64), String>>,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: PreTurnPayload = decode(input)?;
    let key = (payload.session_id.clone(), payload.turn_id);
    if let Some(alias) = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key)
    {
        payload.model_config.provider = SERVICE.to_owned();
        payload.model_config.model = alias;
        return encode(&payload);
    }
    if payload.model_config.provider.trim() != SERVICE {
        return encode(&payload);
    }

    let alias = payload.model_config.model.trim().to_owned();
    if staged::is_alias(&alias) {
        if payload.abort_reason.is_some() {
            return encode(&payload);
        }
        match staged::load(host, Some(&payload.session_id), &payload.model_config).await {
            Ok(turn) => {
                payload.model_config = ModelConfig {
                    max_tokens: payload.model_config.max_tokens,
                    ..turn.concrete_config()
                };
            }
            Err(err) => {
                payload.abort_reason = Some(format!("{}: {}", err.code, err.message));
                return encode(&payload);
            }
        }
    } else if let Ok(Some(profile)) = store::get_profile(host, &alias).await {
        payload.model_config.provider = profile.provider;
        payload.model_config.model = profile.model;
        if payload.model_config.reasoning_effort.is_none() {
            payload.model_config.reasoning_effort = profile.thinking;
        }
    } else {
        return encode(&payload);
    }
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, alias);
    encode(&payload)
}
