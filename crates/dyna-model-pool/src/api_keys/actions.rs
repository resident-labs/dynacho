use nacho_contracts::projects::{AddProjectReq, ProjectInfo, SelectProjectReq};
use nacho_contracts::providers::{
    SaveProviderReq, SelectModelReq, SetReasoningReq, TestProviderReq, TestProviderRes,
};
use nacho_contracts::runtime::{SetDefaultRuntimeReq, SetThreadRuntimeReq};
use nacho_contracts::services;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::providers;
use crate::render;
use crate::state::{self, StudioState};

async fn provider_action<H: Host>(
    host: &H,
    request: &UiActionReq,
) -> Result<UiActionRes, HostError> {
    match request.action_id.as_str() {
        "set_provider" => set_provider(host, &request.payload).await,
        "save_provider" => save_provider(host, &request.payload).await,
        "test_provider" => test_provider(host, &request.payload).await,
        "refresh_models" => refresh_models(host, &request.payload).await,
        "clear_provider_key" => clear_provider_key(host, &request.payload).await,
        "set_reasoning" => set_reasoning(host, &request.payload).await,
        "toggle_pin_model" => toggle_pin_model(host, &request.payload).await,
        _ => set_model(host, &request.payload).await,
    }
}

async fn set_provider<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(provider_id) = state::payload_string(payload, "provider_id") else {
        return Ok(failed("missing provider_id".to_owned()));
    };
    let mut expanded = provider_id.clone();
    update(host, |studio| {
        if studio.selected_provider_id == provider_id {
            studio.selected_provider_id = state::NONE_SELECTED.to_owned();
            expanded = String::new();
        } else {
            studio.selected_provider_id = provider_id.clone();
        }
    })
    .await?;
    Ok(done(json!({ "provider_id": expanded })))
}

async fn toggle_pin_model<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(provider_id) = state::payload_string(payload, "provider_id") else {
        return Ok(failed("missing provider_id".to_owned()));
    };
    let Some(model) = state::payload_string(payload, "model") else {
        return Ok(failed("missing model".to_owned()));
    };
    let pinned = state::toggle_pinned_model(host, &provider_id, &model).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({
        "provider_id": provider_id,
        "model": model,
        "pinned": pinned
    })))
}

async fn refresh_models<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(provider_id) = state::payload_string(payload, "provider_id") else {
        return Ok(failed("missing provider_id".to_owned()));
    };
    match host
        .call(
            services::PROVIDERS,
            "refresh_models",
            json!({ "provider_id": provider_id }),
        )
        .await
    {
        Ok(value) => {
            let (label, count) = serde_json::from_value::<
                nacho_contracts::providers::ProviderStateRes,
            >(value)
            .ok()
            .and_then(|state| {
                state
                    .providers
                    .into_iter()
                    .find(|p| p.id == provider_id)
                    .map(|p| (p.label, p.models.len()))
            })
            .unwrap_or_else(|| (provider_id.clone(), 0));
            update(host, |studio| {
                studio.status_banner = Some(format!("Synced {count} models for {label}."));
            })
            .await?;
            Ok(done(json!({ "provider_id": provider_id, "count": count })))
        }
        Err(error) => Ok(failure(error)),
    }
}

fn provider_id_from_payload(payload: &Value) -> Option<String> {
    state::payload_string(payload, "provider_id").or_else(|| {
        let field_id = state::payload_string(payload, "field_id")?;
        field_id
            .strip_prefix("provider_api_key_")
            .or_else(|| field_id.strip_prefix("provider_base_url_"))
            .map(str::to_owned)
    })
}

fn save_request_from_payload(
    provider_id: &str,
    model: Option<String>,
    payload: &Value,
) -> SaveProviderReq {
    let key_field = format!("provider_api_key_{provider_id}");
    let url_field = format!("provider_base_url_{provider_id}");
    let field_id = state::payload_string(payload, "field_id");
    let direct_key = field_id
        .as_deref()
        .filter(|id| *id == key_field)
        .and_then(|_| state::payload_text(payload, "value"));
    let direct_url = field_id
        .as_deref()
        .filter(|id| *id == url_field)
        .and_then(|_| state::payload_text(payload, "value"));
    SaveProviderReq {
        provider_id: provider_id.to_owned(),
        model,
        api_key: field(payload, &key_field)
            .or_else(|| field(payload, "provider_api_key"))
            .or(direct_key),
        base_url: field(payload, &url_field)
            .or_else(|| field(payload, "provider_base_url"))
            .or(direct_url),
    }
}

async fn save_provider<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(provider_id) = provider_id_from_payload(payload) else {
        return Ok(failed("missing provider_id".to_owned()));
    };
    let view = providers::load(host, &provider_id).await;
    let model = view.selected.as_ref().and_then(|provider| {
        if provider.id == view.state.active_provider_id && !view.state.active_model.is_empty() {
            Some(view.state.active_model.clone())
        } else {
            provider.models.first().cloned()
        }
    });
    let request = save_request_from_payload(&provider_id, model, payload);
    match call_json::<_, _, Value>(host, services::PROVIDERS, "save_provider", &request).await {
        Ok(value) => {
            let banner = connected_banner(&value, &provider_id);
            update(host, |studio| {
                studio.selected_provider_id = provider_id.clone();
                studio.status_banner = Some(banner);
            })
            .await?;
            Ok(done(json!({ "provider_id": provider_id })))
        }
        Err(error) => {
            let res = failure(error);
            let msg = res.message.clone();
            let _ = update(host, |studio| studio.status_banner = msg).await;
            Ok(res)
        }
    }
}

fn connected_banner(value: &Value, provider_id: &str) -> String {
    let parsed = serde_json::from_value::<nacho_contracts::providers::ProviderStateRes>(
        value.clone(),
    )
    .ok();
    let Some(provider) = parsed.and_then(|state| {
        state
            .providers
            .into_iter()
            .find(|preset| preset.id == provider_id)
    }) else {
        return format!("Connected {provider_id}.");
    };
    let count = provider.models.len();
    if count > 0 {
        format!("Connected {} — {count} models loaded.", provider.label)
    } else {
        format!("Connected {}.", provider.label)
    }
}

async fn test_provider<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(provider_id) = state::payload_string(payload, "provider_id") else {
        return Ok(failed("missing provider_id".to_owned()));
    };
    let request = TestProviderReq {
        provider_id,
        model: None,
    };
    match call_json::<_, _, TestProviderRes>(
        host,
        services::PROVIDERS,
        "test_provider",
        &request,
    )
    .await
    {
        Ok(response) => {
            let banner = response.message.clone();
            let _ = update(host, |studio| studio.status_banner = Some(banner)).await;
            if response.ok {
                Ok(done(json!({ "message": response.message })))
            } else {
                Ok(failed(response.message))
            }
        }
        Err(error) => {
            let res = failure(error);
            let msg = res.message.clone();
            let _ = update(host, |studio| studio.status_banner = msg).await;
            Ok(res)
        }
    }
}

async fn clear_provider_key<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(provider_id) = state::payload_string(payload, "provider_id") else {
        return Ok(failed("missing provider_id".to_owned()));
    };
    let view = providers::load(host, &provider_id).await;
    let label = view
        .selected
        .as_ref()
        .filter(|preset| preset.id == provider_id)
        .map_or(provider_id.as_str(), |preset| preset.label.as_str())
        .to_owned();
    let request = json!({ "provider_id": &provider_id });
    if host
        .call(services::PROVIDERS, "clear_key", request)
        .await
        .is_ok()
    {
        let _ = update(host, |studio| {
            studio.selected_provider_id = state::NONE_SELECTED.to_owned();
            studio.status_banner = Some(format!("Disconnected {label}."));
        })
        .await;
        return Ok(done(json!({ "cleared": provider_id })));
    }
    Ok(failed("Could not disconnect provider.".to_owned()))
}

async fn set_model<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(provider_id) = state::payload_string(payload, "provider_id") else {
        return Ok(failed("missing provider_id".to_owned()));
    };
    let Some(model) = state::payload_string(payload, "model") else {
        return Ok(failed("missing model".to_owned()));
    };
    let request = SelectModelReq {
        provider_id: provider_id.clone(),
        model: model.clone(),
        reasoning_effort: None,
    };
    call_json::<_, _, Value>(host, services::PROVIDERS, "select_model", &request).await?;
    update(host, |studio| studio.selected_provider_id = provider_id).await?;
    Ok(done(json!({ "model": model })))
}

async fn set_reasoning<H: Host>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let request: SetReasoningReq = serde_json::from_value(payload.clone())
        .map_err(|error| HostError::new("decode", error.to_string()))?;
    call_json::<_, _, Value>(host, services::PROVIDERS, "set_reasoning", &request).await?;
    state::emit_updated(host).await?;
    Ok(done(json!({ "reasoning_effort": request.reasoning_effort })))
}

pub(super) fn field(payload: &Value, key: &str) -> Option<String> {
    state::payload_field(payload, key).filter(|value| !value.trim().is_empty())
}


pub(super) async fn update<H: Host, F>(host: &H, change: F) -> Result<(), HostError>
where
    F: FnOnce(&mut StudioState),
{
    let mut studio = state::load(host).await?;
    change(&mut studio);
    state::save(host, &studio).await?;
    state::emit_updated(host).await
}

pub(super) fn done(data: Value) -> UiActionRes {
    UiActionRes {
        ok: true,
        message: None,
        data,
    }
}

pub(super) fn failed(message: String) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message),
        data: Value::Null,
    }
}

pub(super) fn failure(error: HostError) -> UiActionRes {
    let message = if error.code.is_empty() || error.code == "kernel" {
        error.message
    } else {
        format!("{}: {}", error.code, error.message)
    };
    failed(message)
}
