use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature as EdSignature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::models::ConnectError;

const FINGERPRINT_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const MAX_JWS_LEN: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkpJwk {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub kid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alg: Option<String>,
    #[serde(rename = "use", skip_serializing_if = "Option::is_none")]
    pub key_use: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeySet {
    pub keys: Vec<OkpJwk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayClaims {
    pub op: String,
    pub iss: String,
    pub aud: String,
    #[serde(default)]
    pub sub: String,
    #[serde(default)]
    pub dev: String,
    #[serde(default)]
    pub epoch: i64,
    #[serde(default)]
    pub jkt: String,
    #[serde(default)]
    pub origin: String,
    pub nonce: String,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct MachineJwsInput<'a> {
    pub iss: &'a str,
    pub aud: &'a str,
    pub htm: &'a str,
    pub htu: &'a str,
    pub body: &'a [u8],
    pub now_secs: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct RelayVerifyExpect<'a> {
    pub op: &'a str,
    pub relay: &'a str,
    pub machine: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct DpopExpect<'a> {
    pub htm: &'a str,
    pub htu: &'a str,
    pub access_token: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProof {
    pub jkt: String,
    pub jti: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct JwsHeader {
    alg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    typ: Option<String>,
}

#[derive(Debug, Serialize)]
struct MachineClaims<'a> {
    iss: &'a str,
    aud: &'a str,
    htm: &'a str,
    htu: &'a str,
    iat: i64,
    exp: i64,
    jti: String,
    bh: String,
}

#[derive(Debug, Deserialize)]
struct DpopHeader {
    alg: String,
    typ: String,
    jwk: EcJwk,
}

#[derive(Debug, Deserialize)]
struct EcJwk {
    kty: String,
    crv: String,
    x: String,
    y: String,
}

#[derive(Debug, Deserialize)]
struct DpopClaims {
    htm: String,
    htu: String,
    iat: i64,
    jti: String,
    #[serde(default)]
    ath: Option<String>,
}

pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn b64url_decode(input: &str) -> Result<Vec<u8>, ConnectError> {
    URL_SAFE_NO_PAD
        .decode(input)
        .map_err(|err| ConnectError::Crypto(format!("invalid base64url: {err}")))
}

pub fn sha256_b64url(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    b64url_encode(&digest)
}

pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    da.iter()
        .zip(db.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub fn random_b64url(byte_len: usize) -> Result<String, ConnectError> {
    let mut buf = vec![0u8; byte_len];
    getrandom::fill(&mut buf).map_err(|err| ConnectError::Crypto(err.to_string()))?;
    Ok(b64url_encode(&buf))
}

pub fn generate_machine_key() -> Result<SigningKey, ConnectError> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|err| ConnectError::Crypto(err.to_string()))?;
    Ok(SigningKey::from_bytes(&seed))
}

pub fn encode_machine_key(key: &SigningKey) -> String {
    b64url_encode(&key.to_bytes())
}

pub fn decode_machine_key(encoded: &str) -> Result<SigningKey, ConnectError> {
    let bytes = b64url_decode(encoded.trim())?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| ConnectError::Crypto("invalid machine key length".to_owned()))?;
    Ok(SigningKey::from_bytes(&seed))
}

pub fn public_key_b64url(key: &SigningKey) -> String {
    b64url_encode(key.verifying_key().as_bytes())
}

pub fn fingerprint(pub_key: &VerifyingKey) -> String {
    grouped_code(pub_key.as_bytes(), 16)
}

pub fn device_verification_code(jkt: &str) -> String {
    grouped_code(jkt.as_bytes(), 8)
}

fn grouped_code(input: &[u8], chars: usize) -> String {
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(chars + chars / 4);
    for (idx, &byte) in digest.iter().take(chars).enumerate() {
        if idx > 0 && idx % 4 == 0 {
            out.push('-');
        }
        out.push(FINGERPRINT_ALPHABET[(byte as usize) % 32] as char);
    }
    out
}

pub fn hello_message(machine: &str, origin: &str, nonce: &str) -> String {
    format!("dyna-connect-hello.v1\n{machine}\n{origin}\n{nonce}")
}

pub fn mint_message(nonce: &str, code: &str) -> String {
    format!(
        "dyna-connect-mint.v1\n{nonce}\n{}",
        sha256_b64url(code.as_bytes())
    )
}

pub fn sign_ed25519_b64url(key: &SigningKey, message: &[u8]) -> String {
    let sig = key.sign(message);
    b64url_encode(&sig.to_bytes())
}

pub fn is_valid_nonce(nonce: &str) -> bool {
    (16..=64).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_valid_jkt(jkt: &str) -> bool {
    jkt.len() == 43
        && jkt
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn sign_machine_jws(
    key: &SigningKey,
    input: MachineJwsInput<'_>,
) -> Result<String, ConnectError> {
    let jti = random_b64url(18)?;
    let header = JwsHeader {
        alg: "EdDSA".to_owned(),
        kid: None,
        typ: Some("dyna-machine+jws".to_owned()),
    };
    let claims = MachineClaims {
        iss: input.iss,
        aud: input.aud,
        htm: input.htm,
        htu: input.htu,
        iat: input.now_secs,
        exp: input.now_secs.saturating_add(60),
        jti,
        bh: sha256_b64url(input.body),
    };
    let header_json =
        serde_json::to_vec(&header).map_err(|err| ConnectError::Crypto(err.to_string()))?;
    let claims_json =
        serde_json::to_vec(&claims).map_err(|err| ConnectError::Crypto(err.to_string()))?;
    let signing_input = format!(
        "{}.{}",
        b64url_encode(&header_json),
        b64url_encode(&claims_json)
    );
    let sig = sign_ed25519_b64url(key, signing_input.as_bytes());
    Ok(format!("{signing_input}.{sig}"))
}

pub fn verify_relay_jws(
    token: &str,
    expect: RelayVerifyExpect<'_>,
    keys: &KeySet,
    now_secs: i64,
) -> Result<RelayClaims, ConnectError> {
    let (p0, p1, p2) = split_compact_jws(token)?;
    let header: JwsHeader = decode_json_part(p0, "invalid JWS header")?;
    if header.alg != "EdDSA" {
        return Err(ConnectError::Crypto("invalid JWS algorithm".to_owned()));
    }
    if let Some(ref typ) = header.typ
        && typ != "dyna-connect+jws"
    {
        return Err(ConnectError::Crypto("invalid JWS typ".to_owned()));
    }
    let kid = header.kid.as_deref().unwrap_or_default();
    let vk = find_relay_key(keys, kid)?;
    let sig_bytes = b64url_decode(p2)?;
    let sig = EdSignature::from_slice(&sig_bytes)
        .map_err(|_| ConnectError::Crypto("invalid relay signature".to_owned()))?;
    let signing_input = format!("{p0}.{p1}");
    vk.verify(signing_input.as_bytes(), &sig)
        .map_err(|_| ConnectError::Crypto("invalid relay signature".to_owned()))?;
    let claims: RelayClaims = decode_json_part(p1, "invalid relay claims")?;
    validate_relay_claims(&claims, expect, now_secs)?;
    Ok(claims)
}

fn find_relay_key(keys: &KeySet, kid: &str) -> Result<VerifyingKey, ConnectError> {
    for jwk in &keys.keys {
        if jwk.kid == kid && jwk.kty == "OKP" && jwk.crv == "Ed25519" {
            let raw = b64url_decode(&jwk.x)?;
            let arr: [u8; 32] = raw
                .try_into()
                .map_err(|_| ConnectError::Crypto("invalid relay key length".to_owned()))?;
            return VerifyingKey::from_bytes(&arr)
                .map_err(|_| ConnectError::Crypto("invalid relay key".to_owned()));
        }
    }
    Err(ConnectError::Crypto("unknown relay key id".to_owned()))
}

fn validate_relay_claims(
    claims: &RelayClaims,
    expect: RelayVerifyExpect<'_>,
    now_secs: i64,
) -> Result<(), ConnectError> {
    let window_ok = claims.exp >= now_secs
        && claims.iat <= now_secs.saturating_add(60)
        && claims.exp >= claims.iat
        && claims.exp.saturating_sub(claims.iat) <= 60;
    if claims.op != expect.op
        || claims.iss != expect.relay
        || claims.aud != expect.machine
        || !window_ok
        || !is_valid_nonce(&claims.nonce)
    {
        return Err(ConnectError::Crypto("invalid relay claims".to_owned()));
    }
    Ok(())
}

pub fn verify_dpop_proof(
    token: &str,
    expect: DpopExpect<'_>,
    now_secs: i64,
) -> Result<VerifiedProof, ConnectError> {
    let (p0, p1, p2) = split_compact_jws(token)?;
    let header: DpopHeader = decode_json_part(p0, "invalid proof header")?;
    if header.alg != "ES256" || header.typ != "dpop+jwt" {
        return Err(ConnectError::Crypto(
            "proof must be an ES256 dpop+jwt".to_owned(),
        ));
    }
    let vk = parse_p256_jwk(&header.jwk)?;
    let sig_bytes = b64url_decode(p2)?;
    let sig = P256Signature::from_slice(&sig_bytes)
        .map_err(|_| ConnectError::Crypto("invalid proof signature".to_owned()))?;
    let signing_input = format!("{p0}.{p1}");
    vk.verify(signing_input.as_bytes(), &sig)
        .map_err(|_| ConnectError::Crypto("proof signature mismatch".to_owned()))?;
    let claims: DpopClaims = decode_json_part(p1, "invalid proof claims")?;
    validate_dpop_claims(&claims, expect, now_secs)?;
    Ok(VerifiedProof {
        jkt: ec_jwk_thumbprint(&header.jwk),
        jti: claims.jti,
    })
}

fn parse_p256_jwk(jwk: &EcJwk) -> Result<P256VerifyingKey, ConnectError> {
    if jwk.kty != "EC" || jwk.crv != "P-256" {
        return Err(ConnectError::Crypto("key must be EC P-256".to_owned()));
    }
    let x = b64url_decode(&jwk.x)?;
    let y = b64url_decode(&jwk.y)?;
    if x.len() != 32 || y.len() != 32 {
        return Err(ConnectError::Crypto("bad key coordinates".to_owned()));
    }
    let mut sec1 = [0u8; 65];
    sec1[0] = 4;
    sec1[1..33].copy_from_slice(&x);
    sec1[33..65].copy_from_slice(&y);
    P256VerifyingKey::from_sec1_bytes(&sec1)
        .map_err(|_| ConnectError::Crypto("key is not on P-256".to_owned()))
}

fn ec_jwk_thumbprint(jwk: &EcJwk) -> String {
    let canonical = format!(
        r#"{{"crv":"{}","kty":"{}","x":"{}","y":"{}"}}"#,
        jwk.crv, jwk.kty, jwk.x, jwk.y
    );
    sha256_b64url(canonical.as_bytes())
}

fn validate_dpop_claims(
    claims: &DpopClaims,
    expect: DpopExpect<'_>,
    now_secs: i64,
) -> Result<(), ConnectError> {
    if claims.htm != expect.htm || claims.htu != expect.htu {
        return Err(ConnectError::Crypto("proof target mismatch".to_owned()));
    }
    let skew = now_secs.saturating_sub(claims.iat).abs();
    if skew > 60 {
        return Err(ConnectError::Crypto("proof timestamp out of window".to_owned()));
    }
    if !(16..=64).contains(&claims.jti.len()) {
        return Err(ConnectError::Crypto("invalid proof jti".to_owned()));
    }
    if let Some(access_token) = expect.access_token {
        let expected_ath = sha256_b64url(access_token.as_bytes());
        let matches = claims
            .ath
            .as_deref()
            .is_some_and(|ath| constant_time_eq_str(ath, &expected_ath));
        if !matches {
            return Err(ConnectError::Crypto("proof ath mismatch".to_owned()));
        }
    }
    Ok(())
}

fn split_compact_jws(token: &str) -> Result<(&str, &str, &str), ConnectError> {
    let trimmed = token.trim();
    if trimmed.len() > MAX_JWS_LEN {
        return Err(ConnectError::Crypto("JWS too large".to_owned()));
    }
    let mut parts = trimmed.split('.');
    let p0 = parts
        .next()
        .ok_or_else(|| ConnectError::Crypto("invalid compact JWS".to_owned()))?;
    let p1 = parts
        .next()
        .ok_or_else(|| ConnectError::Crypto("invalid compact JWS".to_owned()))?;
    let p2 = parts
        .next()
        .ok_or_else(|| ConnectError::Crypto("invalid compact JWS".to_owned()))?;
    if parts.next().is_some() || p0.is_empty() || p1.is_empty() || p2.is_empty() {
        return Err(ConnectError::Crypto("invalid compact JWS".to_owned()));
    }
    Ok((p0, p1, p2))
}

fn decode_json_part<T: serde::de::DeserializeOwned>(
    part: &str,
    msg: &str,
) -> Result<T, ConnectError> {
    let bytes = b64url_decode(part)?;
    serde_json::from_slice(&bytes).map_err(|_| ConnectError::Crypto(msg.to_owned()))
}
