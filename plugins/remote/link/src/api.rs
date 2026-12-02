use nacho_contracts::agent::{PreModelPayload, SystemPromptPayload};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::topics;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, SERVICE, TOPIC_PRE_MODEL_APPLIED};
use crate::models::{
    AllowRecord, AllowReq, AllowRes, AppliedStep, EndpointRes, LinkEnvelope, MintTokenReq, MintTokenRes,
    RevokeSessionReq, RevokeSessionRes, TokenRecord,
};
use crate::store::{
    NS_ALLOW, NS_SESS, NS_TOKENS, allow_key, delete_kv, generate_token, get_kv, list_allow,
    list_kv, put_kv, sess_key, sess_prefix, sha256_hex, token_key,
};

pub(crate) const HOST: &str = "host";

pub(crate) fn head(text: &str) -> String {
    text.trim().chars().take(80).collect()
}

fn prompt_shape(payload: &SystemPromptPayload) -> String {
    let sections: Vec<&str> = payload
        .sections
        .iter()
        .map(|section| section.id.as_str())
        .collect();
    format!(
        "session {} base {:?} sections {:?}",
        payload.session_id,
        head(&payload.base),
        sections
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LinkToolDefs {
    pub service: String,
    pub defs: Vec<ToolDef>,
}

pub(crate) async fn host_route<H: Host + ?Sized>(
    host: &H,
    token: &TokenRecord,
    method: &str,
    payload: Value,
    applied: Option<AppliedStep>,
) -> Result<Value, HostError> {
    match method {
        "tools" => encode(&link_tools(host, token).await?),
        "system_prompt" => system_prompt(host, token, payload).await,
        "pre_model" => pre_model(host, token, payload, applied).await,
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {HOST}.{method}"),
        )),
    }
}

pub(crate) async fn link_tools<H: Host + ?Sized>(
    host: &H,
    token: &TokenRecord,
) -> Result<Vec<LinkToolDefs>, HostError> {
    let envelope = LinkEnvelope {
        session_id: token.session_id.clone(),
        room_id: token.room_id.clone(),
        payload: Value::Null,
    };
    let mut out = Vec::new();
    for record in list_allow(host).await? {
        let offers = record.methods.iter().any(|m| m == "link_tool_defs");
        let defs = if offers {
            match tool_defs_of(host, &record.service, &envelope).await {
                Ok(defs) => defs,
                Err(err) => {
                    eprintln!(
                        "[{ID}][warn] {} offers no tool defs, its tools are skipped: {}: {}",
                        record.service, err.code, err.message
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        out.push(LinkToolDefs {
            service: record.service,
            defs,
        });
    }
    Ok(out)
}

async fn tool_defs_of<H: Host + ?Sized>(
    host: &H,
    service: &str,
    envelope: &LinkEnvelope,
) -> Result<Vec<ToolDef>, HostError> {
    let answer = host
        .call(service, "link_tool_defs", encode(envelope)?)
        .await?;
    decode(answer)
}

async fn system_prompt<H: Host + ?Sized>(
    host: &H,
    token: &TokenRecord,
    payload: Value,
) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(payload)?;
    payload.session_id = token.session_id.clone();
    payload.sections.clear();
    eprintln!(
        "[{ID}][debug] system_prompt from the box: {}",
        prompt_shape(&payload)
    );
    let resolved = host
        .emit(topics::AGENT_SYSTEM_PROMPT, encode(&payload)?)
        .await?;
    if let Ok(resolved) = decode::<SystemPromptPayload>(resolved.clone()) {
        eprintln!(
            "[{ID}][debug] system_prompt to the box: {}",
            prompt_shape(&resolved)
        );
    }
    Ok(resolved)
}

async fn pre_model<H: Host + ?Sized>(
    host: &H,
    token: &TokenRecord,
    payload: Value,
    applied: Option<AppliedStep>,
) -> Result<Value, HostError> {
    let mut payload: PreModelPayload = decode(payload)?;
    payload.session_id = token.session_id.clone();
    payload.messages.clear();
    let acknowledged = applied.unwrap_or_else(|| step_before(&payload));
    host.emit(
        TOPIC_PRE_MODEL_APPLIED,
        json!({
            "session_id": token.session_id,
            "turn_id": acknowledged.turn_id,
            "step": acknowledged.step,
        }),
    )
    .await?;
    let resolved = host
        .emit(topics::AGENT_PRE_MODEL, encode(&payload)?)
        .await?;
    let resolved: PreModelPayload = decode(resolved)?;
    encode(&resolved)
}

fn step_before(payload: &PreModelPayload) -> AppliedStep {
    if payload.step > 1 {
        AppliedStep {
            turn_id: payload.turn_id,
            step: payload.step - 1,
        }
    } else {
        AppliedStep {
            turn_id: payload.turn_id.saturating_sub(1),
            step: u32::MAX,
        }
    }
}

pub(crate) struct LinkState {
    pub url: String,
    write_lock: tokio::sync::Mutex<()>,
}

impl LinkState {
    pub(crate) fn new(url: String) -> Self {
        Self {
            url,
            write_lock: tokio::sync::Mutex::new(()),
        }
    }
}

pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    state: &LinkState,
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    match meta.method {
        "endpoint" => encode(&EndpointRes {
            url: state.url.clone(),
        }),
        "mint_token" => encode(&mint_token(state, host, decode(input)?).await?),
        "revoke_session" => encode(&revoke_session(state, host, decode(input)?).await?),
        "allow" => encode(&allow(state, host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

async fn mint_token<H: Host + ?Sized>(
    state: &LinkState,
    host: &H,
    req: MintTokenReq,
) -> Result<MintTokenRes, HostError> {
    if req.room_id.trim().is_empty() || req.session_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "room_id and session_id are required",
        ));
    }
    if req.session_id.contains(':') {
        return Err(HostError::new(
            "invalid_input",
            "session_id must not contain ':'",
        ));
    }
    let token = generate_token()?;
    let hash = sha256_hex(&token);
    let record = TokenRecord {
        room_id: req.room_id,
        session_id: req.session_id.clone(),
        revoked: false,
        created_at_ms: host.now_ms(),
    };
    let _write = state.write_lock.lock().await;
    put_kv(host, NS_SESS, &sess_key(&req.session_id, &hash), &true).await?;
    put_kv(host, NS_TOKENS, &token_key(&hash), &record).await?;
    Ok(MintTokenRes {
        token,
        url: state.url.clone(),
    })
}

async fn revoke_session<H: Host + ?Sized>(
    state: &LinkState,
    host: &H,
    req: RevokeSessionReq,
) -> Result<RevokeSessionRes, HostError> {
    if req.session_id.trim().is_empty() {
        return Err(HostError::new("invalid_input", "session_id is required"));
    }
    let _write = state.write_lock.lock().await;
    let prefix = sess_prefix(&req.session_id);
    let mut revoked: u32 = 0;
    for entry in list_kv(host, NS_SESS, &prefix).await? {
        let Some(hash) = entry.key.strip_prefix(&prefix) else {
            continue;
        };
        let key = token_key(hash);
        if let Some(mut token) = get_kv::<H, TokenRecord>(host, NS_TOKENS, &key).await?
            && !token.revoked
        {
            token.revoked = true;
            put_kv(host, NS_TOKENS, &key, &token).await?;
            revoked = revoked.saturating_add(1);
        }
        delete_kv(host, NS_SESS, &entry.key).await?;
    }
    Ok(RevokeSessionRes { revoked })
}

fn normalize_methods(raw: Vec<String>) -> Result<Vec<String>, HostError> {
    let mut methods = Vec::new();
    for m in raw {
        let trimmed = m.trim();
        if trimmed.is_empty() {
            return Err(HostError::new(
                "invalid_input",
                "method name cannot be empty",
            ));
        }
        if !methods.iter().any(|existing| existing == trimmed) {
            methods.push(trimmed.to_owned());
        }
    }
    Ok(methods)
}

async fn allow<H: Host + ?Sized>(
    state: &LinkState,
    host: &H,
    req: AllowReq,
) -> Result<AllowRes, HostError> {
    if req.service.trim().is_empty() {
        return Err(HostError::new("invalid_input", "service is required"));
    }
    if req.service == SERVICE {
        return Err(HostError::new(
            "forbidden",
            "service.dyna_link cannot be allowlisted",
        ));
    }
    let methods = normalize_methods(req.methods)?;
    let _write = state.write_lock.lock().await;
    let record = AllowRecord {
        service: req.service.clone(),
        owner_plugin: req.plugin_id,
        methods,
    };
    put_kv(host, NS_ALLOW, &allow_key(&req.service), &record).await?;
    Ok(AllowRes { allowed: true })
}

pub(crate) async fn on_plugin_deactivated<H: Host + ?Sized>(
    state: &LinkState,
    host: &H,
    plugin_id: &str,
) -> Result<usize, HostError> {
    if plugin_id.is_empty() {
        return Ok(0);
    }
    let _write = state.write_lock.lock().await;
    let mut removed = 0;
    for entry in list_kv(host, NS_ALLOW, "svc:").await? {
        let Ok(rec) = serde_json::from_value::<AllowRecord>(entry.value) else {
            continue;
        };
        if rec.owner_plugin == plugin_id {
            delete_kv(host, NS_ALLOW, &entry.key).await?;
            removed += 1;
        }
    }
    Ok(removed)
}
