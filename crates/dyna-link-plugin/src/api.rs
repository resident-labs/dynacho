use dyna_caller::CallerPolicy;
use serde_json::Value;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ROOMS_PLUGIN_ID, SERVICE};
use crate::models::{
    AllowRecord, AllowReq, AllowRes, EndpointRes, MintTokenReq, MintTokenRes, RevokeSessionReq,
    RevokeSessionRes, TokenRecord,
};
use crate::store::{
    self, MAX_CAS_ATTEMPTS, NS_ALLOW, NS_SESS, NS_TOKENS, allow_key, cas_exhausted, commit_batch,
    delete_op, generate_token, get_allow, get_kv, get_session_tokens, is_cas_conflict, list_kv,
    put_op, sess_key, sha256_hex, token_key,
};

pub(crate) struct LinkState {
    pub url: String,
}

impl LinkState {
    pub(crate) fn new(url: String) -> Self {
        Self { url }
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
        "revoke_session" => encode(&revoke_session(host, meta.caller, decode(input)?).await?),
        "allow" => encode(&allow(host, meta.caller, decode(input)?).await?),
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
    let token = generate_token()?;
    let hash = sha256_hex(&token);
    let record = TokenRecord {
        room_id: req.room_id,
        session_id: req.session_id.clone(),
        revoked: false,
        created_at_ms: host.now_ms(),
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut sess_v = get_session_tokens(host, &req.session_id).await?;
        if !sess_v.value.token_hashes.contains(&hash) {
            sess_v.value.token_hashes.push(hash.clone());
        }
        let ops = vec![
            put_op(NS_TOKENS, token_key(&hash), &record, Some(0))?,
            put_op(
                NS_SESS,
                sess_key(&req.session_id),
                &sess_v.value,
                Some(sess_v.version),
            )?,
        ];
        match commit_batch(host, ops).await {
            Ok(_) => {
                return Ok(MintTokenRes {
                    token,
                    url: state.url.clone(),
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("mint_token"))
}

async fn revoke_session<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: RevokeSessionReq,
) -> Result<RevokeSessionRes, HostError> {
    check_caller(caller, "revoke_session")?;
    if req.session_id.trim().is_empty() {
        return Err(HostError::new("invalid_input", "session_id is required"));
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut sess_v = get_session_tokens(host, &req.session_id).await?;
        if sess_v.value.token_hashes.is_empty() {
            return Ok(RevokeSessionRes { revoked: 0 });
        }
        let mut ops = Vec::new();
        let mut revoked: u32 = 0;
        for hash in &sess_v.value.token_hashes {
            let key = token_key(hash);
            if let Some(mut tok_v) = get_kv::<H, TokenRecord>(host, NS_TOKENS, &key).await?
                && !tok_v.value.revoked
            {
                tok_v.value.revoked = true;
                ops.push(put_op(NS_TOKENS, key, &tok_v.value, Some(tok_v.version))?);
                revoked = revoked.saturating_add(1);
            }
        }
        sess_v.value.token_hashes.clear();
        ops.push(put_op(
            NS_SESS,
            sess_key(&req.session_id),
            &sess_v.value,
            Some(sess_v.version),
        )?);
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(RevokeSessionRes { revoked }),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("revoke_session"))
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
    for _ in 0..MAX_CAS_ATTEMPTS {
        let existing = get_allow(host, &req.service).await?;
        if let Some(ref found) = existing
            && found.value.owner_plugin != plugin
        {
            return Err(HostError::new(
                "forbidden",
                format!(
                    "service '{}' allowlist is owned by '{}'",
                    req.service, found.value.owner_plugin
                ),
            ));
        }
        let expected_ver = existing.map_or(0, |v| v.version);
        let record = AllowRecord {
            service: req.service.clone(),
            owner_plugin: plugin.to_owned(),
            methods: methods.clone(),
        };
        let ops = vec![put_op(
            NS_ALLOW,
            allow_key(&req.service),
            &record,
            Some(expected_ver),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(AllowRes { allowed: true }),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("allow"))
}

pub(crate) async fn on_plugin_deactivated<H: Host + ?Sized>(
    host: &H,
    plugin_id: &str,
) -> Result<usize, HostError> {
    if plugin_id.is_empty() {
        return Ok(0);
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        let entries = list_kv(host, NS_ALLOW, "svc:").await?;
        let mut ops = Vec::new();
        for entry in entries {
            let Ok(rec) = serde_json::from_value::<AllowRecord>(entry.value) else {
                continue;
            };
            if rec.owner_plugin != plugin_id {
                continue;
            }
            if let Some(ver) = get_kv::<H, AllowRecord>(host, NS_ALLOW, &entry.key).await?
                && ver.value.owner_plugin == plugin_id
            {
                ops.push(delete_op(NS_ALLOW, entry.key, Some(ver.version)));
            }
        }
        let removed = ops.len();
        if removed == 0 {
            return Ok(0);
        }
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(removed),
            Err(err) if store::is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("on_plugin_deactivated"))
}
