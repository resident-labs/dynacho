use dyna_caller::CallerPolicy;
use serde_json::Value;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ROOMS_PLUGIN_ID, SERVICE};
use crate::models::{
    AllowRecord, AllowReq, AllowRes, EndpointRes, MintTokenReq, MintTokenRes, RevokeSessionReq,
    RevokeSessionRes, TokenRecord,
};
use crate::store::{
    NS_ALLOW, NS_SESS, NS_TOKENS, allow_key, delete_kv, generate_token, get_allow, get_kv, list_kv,
    put_kv, sess_key, sess_prefix, sha256_hex, token_key,
};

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
    pub caller: Option<&'a str>,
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
        "mint_token" => encode(&mint_token(state, host, meta.caller, decode(input)?).await?),
        "revoke_session" => encode(&revoke_session(state, host, meta.caller, decode(input)?).await?),
        "allow" => encode(&allow(state, host, meta.caller, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow("mint_token", &[ROOMS_PLUGIN_ID])
        .allow("revoke_session", &[ROOMS_PLUGIN_ID])
        .allow_any("allow")
}

fn check_caller(caller: Option<&str>, method: &str) -> Result<(), HostError> {
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))
}

async fn mint_token<H: Host + ?Sized>(
    state: &LinkState,
    host: &H,
    caller: Option<&str>,
    req: MintTokenReq,
) -> Result<MintTokenRes, HostError> {
    check_caller(caller, "mint_token")?;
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
    caller: Option<&str>,
    req: RevokeSessionReq,
) -> Result<RevokeSessionRes, HostError> {
    check_caller(caller, "revoke_session")?;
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
            return Err(HostError::new("invalid_input", "method name cannot be empty"));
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
    caller: Option<&str>,
    req: AllowReq,
) -> Result<AllowRes, HostError> {
    check_caller(caller, "allow")?;
    let plugin = caller
        .filter(|id| !id.is_empty())
        .ok_or_else(|| HostError::new("forbidden", "allow requires a known plugin caller_id"))?;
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
    if let Some(found) = get_allow(host, &req.service).await?
        && found.owner_plugin != plugin
    {
        return Err(HostError::new(
            "forbidden",
            format!(
                "service '{}' allowlist is owned by '{}'",
                req.service, found.owner_plugin
            ),
        ));
    }
    let record = AllowRecord {
        service: req.service.clone(),
        owner_plugin: plugin.to_owned(),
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
