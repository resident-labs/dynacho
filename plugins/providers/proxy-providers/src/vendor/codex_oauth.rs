use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::store::{AccountRecord, SecretString, TokenGrant};
use crate::vendor::codex::{
    CODEX_DEFAULT_PLAN_TYPE, CODEX_DEFAULT_REDIRECT_URI, CodexJwtClaims, CodexMetadataUpdate,
    non_empty_str,
};
use crate::vendor::{ExchangeOAuthRes, RefreshOutcome, VendorError};

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    refresh_token: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    id_token: String,
    expires_in: Option<i64>,
}

impl OAuthTokenResponse {
    fn expires_at(&self, now_secs: i64) -> i64 {
        if let Some(expires_in) = self.expires_in {
            return now_secs.saturating_add(expires_in.max(0));
        }
        parse_jwt_claims(self.access_token.trim())
            .ok()
            .and_then(|claims| claims.exp)
            .unwrap_or(now_secs)
    }
}

fn null_as_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn parse_refresh_response(
    body: &[u8],
    account: &AccountRecord,
    now_secs: i64,
) -> Result<RefreshOutcome, VendorError> {
    let token_resp: OAuthTokenResponse = serde_json::from_slice(body)
        .map_err(|_| VendorError::Other("failed to parse codex refresh response".to_owned()))?;
    if token_resp.access_token.trim().is_empty() {
        return Err(VendorError::Other(
            "codex refresh response missing access_token".to_owned(),
        ));
    }
    let expires_at = token_resp.expires_at(now_secs);
    let refresh_token = if token_resp.refresh_token.trim().is_empty() {
        account.grant.refresh_token.clone()
    } else {
        SecretString::new(token_resp.refresh_token)
    };
    let claims = parse_jwt_claims(&token_resp.id_token).ok();
    let update = CodexMetadataUpdate {
        chatgpt_account_id: claims
            .as_ref()
            .map(|c| c.chatgpt_account_id.clone())
            .filter(|s| !s.is_empty()),
        email: claims
            .as_ref()
            .map(|c| c.email.clone())
            .filter(|s| !s.is_empty()),
        plan_type: claims
            .as_ref()
            .map(|c| c.plan_type.clone())
            .filter(|s| !s.is_empty()),
        id_token: (!token_resp.id_token.trim().is_empty()).then_some(token_resp.id_token),
    };
    let merged_meta = merge_codex_metadata(&account.vendor_meta_json, &update);
    Ok(RefreshOutcome {
        grant: TokenGrant {
            access_token: SecretString::new(token_resp.access_token),
            refresh_token,
            expires_at,
        },
        vendor_meta_json: Some(merged_meta),
    })
}

pub(crate) fn parse_exchange_response(
    body: &[u8],
    now_secs: i64,
) -> Result<ExchangeOAuthRes, VendorError> {
    let token_resp: OAuthTokenResponse = serde_json::from_slice(body)
        .map_err(|_| VendorError::InvalidExchangeResponse("invalid JSON or token fields"))?;
    if token_resp.access_token.trim().is_empty() {
        return Err(VendorError::InvalidExchangeResponse("missing access_token"));
    }
    if token_resp.refresh_token.trim().is_empty() {
        return Err(VendorError::InvalidExchangeResponse("missing refresh_token"));
    }
    let claims = parse_jwt_claims(&token_resp.id_token).unwrap_or_default();
    let identity = if !claims.email.is_empty() {
        claims.email.clone()
    } else {
        claims.chatgpt_account_id.clone()
    };
    if identity.trim().is_empty() {
        return Err(VendorError::InvalidExchangeResponse("missing account identity"));
    }
    let label = identity.clone();
    let expires_at = token_resp.expires_at(now_secs);
    let update = CodexMetadataUpdate {
        chatgpt_account_id: (!claims.chatgpt_account_id.is_empty())
            .then_some(claims.chatgpt_account_id),
        email: (!claims.email.is_empty()).then_some(claims.email),
        plan_type: Some(if claims.plan_type.is_empty() {
            CODEX_DEFAULT_PLAN_TYPE.to_owned()
        } else {
            claims.plan_type
        }),
        id_token: (!token_resp.id_token.trim().is_empty()).then_some(token_resp.id_token),
    };
    let vendor_meta_json = merge_codex_metadata("{}", &update);
    Ok(ExchangeOAuthRes {
        identity,
        label,
        grant: TokenGrant {
            access_token: SecretString::new(token_resp.access_token),
            refresh_token: SecretString::new(token_resp.refresh_token),
            expires_at,
        },
        vendor_meta_json,
    })
}

pub fn merge_codex_metadata(existing_meta_json: &str, incoming: &CodexMetadataUpdate) -> String {
    let mut map = serde_json::from_str::<Value>(existing_meta_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    map.remove("access_token");
    map.remove("refresh_token");
    if let Some(account_id) = non_empty_opt(incoming.chatgpt_account_id.as_deref()) {
        map.insert(
            "chatgpt_account_id".to_owned(),
            Value::String(account_id.to_owned()),
        );
        map.insert("account_id".to_owned(), Value::String(account_id.to_owned()));
    } else if let Some(existing_id) = resolve_chatgpt_account_id(existing_meta_json) {
        map.insert(
            "chatgpt_account_id".to_owned(),
            Value::String(existing_id.clone()),
        );
        map.insert("account_id".to_owned(), Value::String(existing_id));
    }
    if let Some(email) = non_empty_opt(incoming.email.as_deref()) {
        map.insert("email".to_owned(), Value::String(email.to_owned()));
    }
    if let Some(plan) = non_empty_opt(incoming.plan_type.as_deref()) {
        map.insert("plan_type".to_owned(), Value::String(plan.to_owned()));
    }
    if let Some(id_token) = non_empty_opt(incoming.id_token.as_deref()) {
        map.insert("id_token".to_owned(), Value::String(id_token.to_owned()));
    }
    Value::Object(map).to_string()
}

pub fn resolve_chatgpt_account_id(vendor_meta_json: &str) -> Option<String> {
    let root = serde_json::from_str::<Value>(vendor_meta_json).ok()?;
    if let Some(id) = non_empty_str(root.get("chatgpt_account_id")) {
        return Some(id.to_owned());
    }
    if let Some(id) = non_empty_str(root.get("account_id")) {
        return Some(id.to_owned());
    }
    let id_token = non_empty_str(root.get("id_token"))?;
    let claims = parse_jwt_claims(id_token).ok()?;
    (!claims.chatgpt_account_id.is_empty()).then_some(claims.chatgpt_account_id)
}

pub fn parse_jwt_claims(token: &str) -> Result<CodexJwtClaims, VendorError> {
    let mut parts = token.split('.');
    let _header = parts
        .next()
        .ok_or_else(|| VendorError::Other("invalid JWT format".to_owned()))?;
    let payload_b64 = parts
        .next()
        .ok_or_else(|| VendorError::Other("invalid JWT format".to_owned()))?;
    let _sig = parts
        .next()
        .ok_or_else(|| VendorError::Other("invalid JWT format".to_owned()))?;
    if parts.next().is_some() {
        return Err(VendorError::Other("invalid JWT format".to_owned()));
    }
    let payload_bytes = base64url_decode(payload_b64)
        .map_err(|_| VendorError::Other("invalid JWT base64 payload".to_owned()))?;
    let root: Value = serde_json::from_slice(&payload_bytes)
        .map_err(|_| VendorError::Other("invalid JWT JSON payload".to_owned()))?;
    let auth_info = root.get("https://api.openai.com/auth");
    let email = non_empty_str(root.get("email")).unwrap_or("").to_owned();
    let chatgpt_account_id = auth_info
        .and_then(|a| non_empty_str(a.get("chatgpt_account_id")))
        .unwrap_or("")
        .to_owned();
    let plan_type = auth_info
        .and_then(|a| non_empty_str(a.get("chatgpt_plan_type")))
        .unwrap_or(CODEX_DEFAULT_PLAN_TYPE)
        .to_owned();
    Ok(CodexJwtClaims {
        exp: root.get("exp").and_then(Value::as_i64),
        email,
        chatgpt_account_id,
        plan_type,
    })
}

pub(crate) fn normalize_redirect_uri(uri: &str) -> &str {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        CODEX_DEFAULT_REDIRECT_URI
    } else {
        trimmed
    }
}

pub fn build_codex_auth_url(
    auth_url: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    let query = encode_form_pairs(&[
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("scope", "openid email profile offline_access"),
        ("state", state),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
        ("prompt", "login"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
    ]);
    format!("{auth_url}?{query}")
}

pub(crate) fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        percent_encode_into(k, &mut out);
        out.push('=');
        percent_encode_into(v, &mut out);
    }
    out
}

fn percent_encode_into(input: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
}

pub(crate) fn generate_pkce_verifier() -> Result<String, VendorError> {
    let mut bytes = [0_u8; 96];
    getrandom::fill(&mut bytes)
        .map_err(|_| VendorError::Other("failed to read random bytes".to_owned()))?;
    Ok(base64url_encode(&bytes))
}

pub fn compute_pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_encode(&digest)
}

pub fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(n & 0x3f) as usize]));
        }
    }
    out
}

pub fn base64url_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    let stripped = input.trim_end_matches('=');
    let mut out = Vec::with_capacity((stripped.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in stripped.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return Err("invalid base64url character"),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn non_empty_opt(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}
