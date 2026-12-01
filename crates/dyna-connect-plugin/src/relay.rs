use std::time::Duration;

use ed25519_dalek::SigningKey;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;
use wreq::Client;
use wreq::redirect::Policy;

use crate::crypto::{
    KeySet, MachineJwsInput, public_key_b64url, sha256_b64url, sign_machine_jws,
};
use crate::models::{MachineInfo, RelayRoute};

const RELAY_TIMEOUT_SECS: u64 = 15;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_JWKS_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum RelayError {
    #[error("relay returned HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("relay network error: {0}")]
    Network(String),
    #[error("relay protocol error: {0}")]
    Protocol(String),
    #[error("relay signing error: {0}")]
    Crypto(String),
}

impl RelayError {
    pub fn is_transient_for_grace(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::Http { status, .. } => *status >= 500 || *status == 429 || *status == 408,
            Self::Protocol(_) | Self::Crypto(_) => false,
        }
    }

    pub fn is_auth_refusal(&self) -> bool {
        matches!(
            self,
            Self::Http {
                status: 401 | 403 | 410,
                ..
            }
        )
    }

    pub fn is_gone(&self) -> bool {
        matches!(self, Self::Http { status: 410, .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkStartRes {
    pub id: String,
    pub user_code: String,
    pub url: String,
    pub fingerprint: String,
    pub expires: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPollRes {
    pub status: String,
    #[serde(default)]
    pub machine: Option<MachineInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRes {
    pub active: bool,
    pub epoch: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StartLinkBody<'a> {
    pubkey: String,
    poll_hash: String,
    name: &'a str,
    app_port: u16,
}

#[derive(Debug, Serialize)]
struct PollLinkBody<'a> {
    id: &'a str,
    secret: &'a str,
}

#[derive(Debug, Serialize)]
struct MachineBody<'a> {
    machine: &'a str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OriginBody<'a> {
    machine: &'a str,
    app_port: u16,
}

#[derive(Debug, Serialize)]
struct RoutesBody<'a> {
    machine: &'a str,
    routes: &'a [RelayRoute],
}

#[derive(Debug, Serialize)]
struct GrantBody<'a> {
    machine: &'a str,
    user: &'a str,
    dev: &'a str,
}

#[derive(Debug, Deserialize)]
struct MachineStatusWrapper {
    machine: MachineInfo,
}

#[derive(Debug, Deserialize)]
struct TunnelTokenWrapper {
    token: String,
}

#[derive(Debug, Deserialize)]
struct OkWrapper {
    #[allow(dead_code)]
    ok: bool,
}

pub fn validate_relay_url(raw: &str) -> Result<String, RelayError> {
    let parsed = Url::parse(raw).map_err(|_| RelayError::Protocol("invalid relay origin".to_owned()))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| RelayError::Protocol("invalid relay origin".to_owned()))?;
    let path_ok = parsed.path().is_empty() || parsed.path() == "/";
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || !path_ok
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(RelayError::Protocol("invalid relay origin".to_owned()));
    }
    let loopback = host == "127.0.0.1" || host == "localhost" || host == "[::1]";
    let scheme_ok = parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback);
    if !scheme_ok {
        return Err(RelayError::Protocol("relay must use HTTPS".to_owned()));
    }
    let port_part = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
    Ok(format!("{}://{host}{port_part}", parsed.scheme()))
}

#[derive(Clone)]
pub struct RelayClient {
    base: String,
    key: SigningKey,
    http: Client,
}

impl RelayClient {
    pub fn new(base: &str, key: SigningKey) -> Result<Self, RelayError> {
        let normalized = validate_relay_url(base)?;
        let http = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(RELAY_TIMEOUT_SECS))
            .build()
            .map_err(|err| RelayError::Network(err.to_string()))?;
        Ok(Self {
            base: normalized,
            key,
            http,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub async fn start_link(
        &self,
        name: &str,
        poll_secret: &str,
        app_port: u16,
        now_secs: i64,
    ) -> Result<LinkStartRes, RelayError> {
        let body = StartLinkBody {
            pubkey: public_key_b64url(&self.key),
            poll_hash: sha256_b64url(poll_secret.as_bytes()),
            name,
            app_port,
        };
        self.post_signed("link", "/v1/link/start", &body, now_secs)
            .await
    }

    pub async fn poll_link(
        &self,
        id: &str,
        secret: &str,
        now_secs: i64,
    ) -> Result<LinkPollRes, RelayError> {
        let body = PollLinkBody { id, secret };
        self.post_signed(id, "/v1/link/poll", &body, now_secs).await
    }

    pub async fn machine_status(
        &self,
        machine: &str,
        now_secs: i64,
    ) -> Result<MachineInfo, RelayError> {
        let body = MachineBody { machine };
        let res: MachineStatusWrapper = self
            .post_signed(machine, "/v1/machine/status", &body, now_secs)
            .await?;
        Ok(res.machine)
    }

    pub async fn tunnel_token(&self, machine: &str, now_secs: i64) -> Result<String, RelayError> {
        let body = MachineBody { machine };
        let res: TunnelTokenWrapper = self
            .post_signed(machine, "/v1/machine/tunnel-token", &body, now_secs)
            .await?;
        if res.token.is_empty() {
            return Err(RelayError::Protocol("empty tunnel token".to_owned()));
        }
        Ok(res.token)
    }

    pub async fn check_grant(
        &self,
        machine: &str,
        user: &str,
        dev: &str,
        now_secs: i64,
    ) -> Result<GrantRes, RelayError> {
        let body = GrantBody { machine, user, dev };
        self.post_signed(machine, "/v1/machine/grant", &body, now_secs)
            .await
    }

    pub async fn report_routes(
        &self,
        machine: &str,
        routes: &[RelayRoute],
        now_secs: i64,
    ) -> Result<(), RelayError> {
        let body = RoutesBody { machine, routes };
        let _: OkWrapper = self
            .post_signed(machine, "/v1/machine/routes", &body, now_secs)
            .await?;
        Ok(())
    }

    pub async fn report_origin(
        &self,
        machine: &str,
        app_port: u16,
        now_secs: i64,
    ) -> Result<(), RelayError> {
        let body = OriginBody { machine, app_port };
        let _: OkWrapper = self
            .post_signed(machine, "/v1/machine/origin", &body, now_secs)
            .await?;
        Ok(())
    }

    pub async fn unlink(&self, machine: &str, now_secs: i64) -> Result<(), RelayError> {
        let body = MachineBody { machine };
        let _: OkWrapper = self
            .post_signed(machine, "/v1/machine/unlink", &body, now_secs)
            .await?;
        Ok(())
    }

    pub async fn fetch_jwks(&self) -> Result<KeySet, RelayError> {
        let url = format!("{}/.well-known/jwks.json", self.base);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|err| RelayError::Network(err.to_string()))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|err| RelayError::Network(err.to_string()))?;
        if status != 200 {
            return Err(RelayError::Http {
                status,
                message: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        if bytes.len() > MAX_JWKS_BYTES {
            return Err(RelayError::Protocol("jwks response too large".to_owned()));
        }
        let keys: KeySet = serde_json::from_slice(&bytes)
            .map_err(|err| RelayError::Protocol(err.to_string()))?;
        if keys.keys.is_empty() {
            return Err(RelayError::Protocol("relay key set is empty".to_owned()));
        }
        Ok(keys)
    }

    async fn post_signed<I: Serialize, O: DeserializeOwned>(
        &self,
        issuer: &str,
        path: &str,
        body: &I,
        now_secs: i64,
    ) -> Result<O, RelayError> {
        let payload =
            serde_json::to_vec(body).map_err(|err| RelayError::Protocol(err.to_string()))?;
        let jws = sign_machine_jws(
            &self.key,
            MachineJwsInput {
                iss: issuer,
                aud: &self.base,
                htm: "POST",
                htu: path,
                body: &payload,
                now_secs,
            },
        )
        .map_err(|err| RelayError::Crypto(err.to_string()))?;
        let url = format!("{}{path}", self.base);
        let resp = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("DynaMachine {jws}"))
            .body(payload)
            .send()
            .await
            .map_err(|err| RelayError::Network(err.to_string()))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|err| RelayError::Network(err.to_string()))?;
        if status != 200 {
            return Err(RelayError::Http {
                status,
                message: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(RelayError::Protocol("relay response too large".to_owned()));
        }
        serde_json::from_slice(&bytes).map_err(|err| RelayError::Protocol(err.to_string()))
    }
}
