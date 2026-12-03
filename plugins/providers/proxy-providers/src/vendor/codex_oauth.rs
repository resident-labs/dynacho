use std::fs::File;
use std::io::Read;

use serde::Deserialize;
use serde_json::Value;

use crate::store::{AccountRecord, SecretString, TokenGrant};
use crate::vendor::codex::{
    CODEX_DEFAULT_PLAN_TYPE, CODEX_DEFAULT_REDIRECT_URI, CodexJwtClaims, CodexMetadataUpdate,
    non_empty_str,
};
use crate::vendor::{ExchangeOAuthRes, RefreshOutcome, VendorError};

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    id_token: String,
    #[serde(default)]
    expires_in: i64,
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
    let refresh_token = if token_resp.refresh_token.trim().is_empty() {
        account.grant.refresh_token.clone()
    } else {
        SecretString::new(token_resp.refresh_token)
    };
    let expires_at = now_secs.saturating_add(token_resp.expires_in.max(0));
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
        .map_err(|_| VendorError::Other("failed to parse codex token exchange response".to_owned()))?;
    if token_resp.access_token.trim().is_empty() {
        return Err(VendorError::Other(
            "codex token exchange missing access_token".to_owned(),
        ));
    }
    if token_resp.refresh_token.trim().is_empty() {
        return Err(VendorError::Other(
            "codex token exchange missing refresh_token".to_owned(),
        ));
    }
    let claims = parse_jwt_claims(&token_resp.id_token).unwrap_or_default();
    let identity = if !claims.email.is_empty() {
        claims.email.clone()
    } else {
        claims.chatgpt_account_id.clone()
    };
    if identity.trim().is_empty() {
        return Err(VendorError::Other(
            "codex token exchange missing account identity".to_owned(),
        ));
    }
    let label = identity.clone();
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
            expires_at: now_secs.saturating_add(token_resp.expires_in.max(0)),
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
    let mut file = File::open("/dev/urandom")
        .map_err(|_| VendorError::Other("failed to open entropy source".to_owned()))?;
    file.read_exact(&mut bytes)
        .map_err(|_| VendorError::Other("failed to read random bytes".to_owned()))?;
    Ok(base64url_encode(&bytes))
}

pub fn compute_pkce_s256_challenge(verifier: &str) -> String {
    let digest = sha256(verifier.as_bytes());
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

const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
    0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
    0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
    0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
    0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
    0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
    0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        sha256_compress(&mut h, block);
    }
    let mut out = [0_u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0_u32; 64];
    for (word, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for (&k, &word) in SHA256_K.iter().zip(w.iter()) {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k)
            .wrapping_add(word);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    let delta = [a, b, c, d, e, f, g, hh];
    for (slot, add) in h.iter_mut().zip(delta) {
        *slot = slot.wrapping_add(add);
    }
}

fn non_empty_opt(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}
