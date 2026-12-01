use std::collections::BTreeMap;

use nacho_contracts::agent::{PreModelMessage, PreModelPayload};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ToolDef};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{ID, PROFILES_SERVICE, SERVICE};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(default, alias = "url")]
    pub bridge_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub session_id: String,
}

impl ClientConfig {
    pub(crate) fn is_configured(&self) -> bool {
        !self.bridge_url.is_empty() && !self.token.is_empty()
    }
}

const ROOMS_SERVICE: &str = "service.dyna_rooms";

#[derive(Debug, Clone, Deserialize)]
struct BridgePreModelRes {
    #[serde(default)]
    append: Vec<PreModelMessage>,
}

#[derive(Debug, Clone, Deserialize)]
struct LinkCallResponse<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H) {
    for spec in dyna_room::tools::tool_specs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def: ToolDef {
                name: spec.name.to_owned(),
                description: spec.description.to_owned(),
                parameters: spec.parameters,
            },
        };
        let _ = call_void(host, services::TOOLS, "register_tool", &req).await;
    }
}

pub(crate) async fn unregister_tools<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn invoke_tool<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    req: InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let body = json!({
        "service": ROOMS_SERVICE,
        "method": "link_tool",
        "payload": {
            "tool_name": req.tool_name,
            "arguments": req.arguments
        }
    });
    let res = post_link(host, cfg, &body).await?;
    if res.status != 200 {
        return Ok(InvokeToolRes {
            ok: false,
            summary: format!("link error ({})", res.status),
            output: res.body,
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: None,
        });
    }
    let parsed: LinkCallResponse<InvokeToolRes> = serde_json::from_str(&res.body)
        .map_err(|err| HostError::new("link_decode", err.to_string()))?;
    if !parsed.ok {
        return Ok(InvokeToolRes {
            ok: false,
            summary: parsed.message.unwrap_or_else(|| "link call failed".to_owned()),
            output: res.body,
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: None,
        });
    }
    parsed
        .result
        .ok_or_else(|| HostError::new("link_decode", "missing result in link response"))
}

pub(crate) async fn complete<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    let body = json!({
        "service": PROFILES_SERVICE,
        "method": "link_complete",
        "payload": req
    });
    let res = post_link(host, cfg, &body).await?;
    let parsed: LinkCallResponse<CompleteRes> = serde_json::from_str(&res.body).map_err(|err| {
        HostError::new("link_error", format!("link answered {}: {err}", res.status))
    })?;
    match parsed {
        LinkCallResponse {
            ok: true,
            result: Some(result),
            ..
        } => Ok(result),
        LinkCallResponse { code, message, .. } => Err(HostError::new(
            code.unwrap_or_else(|| "link_error".to_owned()),
            message.unwrap_or_else(|| format!("link answered {}", res.status)),
        )),
    }
}

pub(crate) async fn on_pre_model<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    mut payload: PreModelPayload,
) -> PreModelPayload {
    let Ok(payload_val) = serde_json::to_value(&payload) else {
        return payload;
    };
    let body = json!({
        "service": ROOMS_SERVICE,
        "method": "link_pre_model",
        "payload": payload_val
    });
    let Ok(res) = post_link(host, cfg, &body).await else {
        return payload;
    };
    if res.status != 200 {
        return payload;
    }
    if let Ok(parsed) = serde_json::from_str::<LinkCallResponse<BridgePreModelRes>>(&res.body)
        && parsed.ok
        && let Some(bridge_res) = parsed.result
    {
        payload.messages.extend(bridge_res.append);
    }
    payload
}

async fn post_link<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    body: &Value,
) -> Result<HttpResponse, HostError> {
    if !cfg.is_configured() {
        return Err(HostError::new(
            "not_configured",
            "bridge_url and token are required in plugin config",
        ));
    }
    let base = cfg.bridge_url.trim().trim_end_matches('/');
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {}", cfg.token));
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    let serialized = serde_json::to_string(body)
        .map_err(|err| HostError::new("serialize", err.to_string()))?;
    let req = HttpRequest {
        method: "POST".to_owned(),
        url: format!("{base}/link/call"),
        headers,
        body: Some(serialized),
    };
    call_json(host, services::HTTP, "request", &req).await
}
