use std::collections::BTreeMap;

use nacho_contracts::agent::{PreModelPayload, SystemPromptPayload};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ToolDef};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::applied::{self, AppliedStep};
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{ID, PROFILES_SERVICE, SERVICE};

const HOST: &str = "host";
const SYSTEM_PROMPT_TRIES: usize = 3;
const PRE_MODEL_TRIES: usize = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(default, alias = "url")]
    pub bridge_url: String,
    #[serde(default)]
    pub token: String,
}

impl ClientConfig {
    pub(crate) fn is_configured(&self) -> bool {
        !self.bridge_url.is_empty() && !self.token.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LinkService {
    pub service: String,
    #[serde(default)]
    pub defs: Vec<ToolDef>,
}

#[derive(Debug, Clone, Default)]
pub struct LinkRoutes {
    services: Vec<LinkService>,
}

impl From<Vec<LinkService>> for LinkRoutes {
    fn from(services: Vec<LinkService>) -> Self {
        Self { services }
    }
}

impl LinkRoutes {
    pub(crate) fn tool_owner(&self, tool: &str) -> Option<&str> {
        self.services
            .iter()
            .find(|service| service.defs.iter().any(|def| def.name == tool))
            .map(|service| service.service.as_str())
    }

}

#[derive(Debug, Deserialize)]
struct LinkCallResponse<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

pub(crate) async fn fetch_routes<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
) -> Result<LinkRoutes, HostError> {
    link_call::<H, Vec<LinkService>>(host, cfg, HOST, "tools", Value::Null)
        .await
        .map(LinkRoutes::from)
}

pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H, routes: &LinkRoutes) {
    unregister_tools(host).await;
    for def in routes.services.iter().flat_map(|service| &service.defs) {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def: def.clone(),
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
    routes: &LinkRoutes,
    req: InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let Some(owner) = routes.tool_owner(&req.tool_name) else {
        return Ok(tool_failure(format!(
            "tool {} is not offered over the link",
            req.tool_name
        )));
    };
    let body = json!({
        "service": owner,
        "method": "link_tool",
        "payload": {
            "tool_name": req.tool_name,
            "arguments": req.arguments
        }
    });
    let res = match post_link(host, cfg, &body).await {
        Ok(res) => res,
        Err(err) => return Ok(tool_failure(format!("link error: {}", err.message))),
    };
    let parsed = serde_json::from_str::<LinkCallResponse<InvokeToolRes>>(&res.body).ok();
    match parsed {
        Some(LinkCallResponse {
            ok: true,
            result: Some(result),
            ..
        }) if res.status == 200 => Ok(result),
        Some(LinkCallResponse { code, message, .. }) => Ok(tool_failure(format!(
            "link error ({}): {}",
            res.status,
            message
                .or(code)
                .unwrap_or_else(|| "link call failed".to_owned())
        ))),
        _ => Ok(tool_failure(format!("link error ({})", res.status))),
    }
}

fn tool_failure(summary: String) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        output: summary.clone(),
        summary,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct LinkForwardReq {
    pub service: String,
    pub method: String,
    #[serde(default)]
    pub payload: Value,
}

pub(crate) async fn call<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    req: LinkForwardReq,
) -> Result<Value, HostError> {
    let service = req.service.trim();
    let method = req.method.trim();
    if service.is_empty() || method.is_empty() {
        return Err(HostError::new(
            "invalid_request",
            "service and method are required",
        ));
    }
    link_call::<H, Value>(host, cfg, service, method, req.payload).await
}

pub(crate) async fn complete<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    let payload = serde_json::to_value(&req).map_err(serialize)?;
    link_call(host, cfg, PROFILES_SERVICE, "link_complete", payload).await
}

pub(crate) async fn on_pre_model<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    mut payload: PreModelPayload,
) -> PreModelPayload {
    let Ok(value) = serde_json::to_value(&payload) else {
        return payload;
    };
    let body = json!({
        "service": HOST,
        "method": "pre_model",
        "payload": value,
        "applied": applied::load(host).await
    });
    match fetch_pre_model(host, cfg, &body).await {
        Ok(host_payload) => {
            payload.messages.extend(host_payload.messages);
            let step = AppliedStep {
                turn_id: payload.turn_id,
                step: payload.step,
            };
            if let Err(err) = applied::save(host, step).await {
                eprintln!(
                    "[{ID}][warn] the applied step was not stored: {}: {}",
                    err.code, err.message
                );
            }
        }
        Err(err) => eprintln!(
            "[{ID}][warn] the host's pre-model appends did not arrive: {}: {}",
            err.code, err.message
        ),
    }
    payload
}

async fn fetch_pre_model<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    body: &Value,
) -> Result<PreModelPayload, HostError> {
    let mut last = HostError::new("link_unreachable", "the host did not answer");
    for _ in 0..PRE_MODEL_TRIES {
        match post_link(host, cfg, body)
            .await
            .and_then(decode_answer::<PreModelPayload>)
        {
            Ok(answer) => return Ok(answer),
            Err(err) => last = err,
        }
    }
    Err(last)
}

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    cfg: &ClientConfig,
    payload: SystemPromptPayload,
) -> Result<SystemPromptPayload, HostError> {
    let value = serde_json::to_value(&payload).map_err(serialize)?;
    let body = json!({
        "service": HOST,
        "method": "system_prompt",
        "payload": value
    });
    let host_payload = post_with_retries::<H, SystemPromptPayload>(host, cfg, &body).await?;
    Ok(merge(payload, host_payload))
}

async fn post_with_retries<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    cfg: &ClientConfig,
    body: &Value,
) -> Result<T, HostError> {
    let mut last = HostError::new("link_unreachable", "the host did not answer");
    for _ in 0..SYSTEM_PROMPT_TRIES {
        match post_link(host, cfg, body).await {
            Ok(res) => return decode_answer(res),
            Err(err) => last = err,
        }
    }
    Err(last)
}

async fn link_call<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    cfg: &ClientConfig,
    service: &str,
    method: &str,
    payload: Value,
) -> Result<T, HostError> {
    let body = json!({
        "service": service,
        "method": method,
        "payload": payload
    });
    let res = post_link(host, cfg, &body).await?;
    decode_answer(res)
}

fn decode_answer<T: DeserializeOwned>(res: HttpResponse) -> Result<T, HostError> {
    let status = res.status;
    let parsed: LinkCallResponse<T> = serde_json::from_str(&res.body).map_err(|err| {
        HostError::new(
            if status == 200 {
                "link_decode"
            } else {
                "link_error"
            },
            format!("link answered {status}: {err}"),
        )
    })?;
    match parsed {
        LinkCallResponse {
            ok: true,
            result: Some(result),
            ..
        } => Ok(result),
        LinkCallResponse { code, message, .. } => Err(HostError::new(
            code.unwrap_or_else(|| "link_error".to_owned()),
            message.unwrap_or_else(|| format!("link answered {status}")),
        )),
    }
}

fn merge(boxed: SystemPromptPayload, host: SystemPromptPayload) -> SystemPromptPayload {
    let ids: Vec<String> = boxed
        .sections
        .iter()
        .map(|section| section.id.clone())
        .collect();
    let mut sections = boxed.sections;
    sections.extend(
        host.sections
            .into_iter()
            .filter(|section| !ids.contains(&section.id)),
    );
    SystemPromptPayload {
        session_id: boxed.session_id,
        base: host.base,
        sections,
    }
}

fn serialize(err: serde_json::Error) -> HostError {
    HostError::new("serialize", err.to_string())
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
    let req = HttpRequest {
        method: "POST".to_owned(),
        url: format!("{base}/link/call"),
        headers,
        body: Some(serde_json::to_string(body).map_err(serialize)?),
    };
    call_json(host, services::HTTP, "request", &req).await
}
