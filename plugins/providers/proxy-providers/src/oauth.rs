use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq,
    ListAccountsRes, UPSERT_ACCOUNT, UpsertAccountReq,
};
use nacho_contracts::browser_auth::{
    AwaitLoopbackReq, AwaitLoopbackRes, CancelLoopbackReq, OpenUrlReq, StartLoopbackReq,
    StartLoopbackRes,
};
use nacho_contracts::services;
use nacho_kernel::{Context, KernelError, Payload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::PLUGIN_ID;
use crate::store::{PoolStore, SecretString, StoreError, Vendor, identities_match};
use crate::vendor::{ExchangeOAuthReq, StartOAuthReq, VendorAdapter};

pub const DEFAULT_OAUTH_EXPIRY_SECS: i64 = 3_600;
const MAX_ATTEMPTS: usize = 128;
const DEFAULT_CLAUDE_REDIRECT_URI: &str = "http://localhost:54545/callback";
const DEFAULT_CODEX_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";

static ATTEMPT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInStatus {
    Pending,
    Exchanging,
    Connected,
    Expired,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartSignInReq {
    pub vendor: Vendor,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub reconnect_account_id: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub loopback_callback_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartSignInRes {
    pub attempt_id: String,
    pub vendor: Vendor,
    pub auth_url: String,
    pub expires_at: i64,
    pub reconnect_account_id: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct SubmitCallbackReq {
    pub attempt_id: String,
    pub input: String,
}

impl fmt::Debug for SubmitCallbackReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubmitCallbackReq")
            .field("attempt_id", &self.attempt_id)
            .field("input", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInStatusRes {
    pub attempt_id: String,
    pub status: SignInStatus,
    pub account_id: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OAuthError {
    #[error("label must be 1 to 128 characters without '@' or newlines")]
    InvalidLabel,

    #[error("sign-in attempt '{0}' not found")]
    AttemptNotFound(String),

    #[error("sign-in attempt has expired")]
    AttemptExpired,

    #[error("sign-in attempt is no longer active")]
    AttemptInactive,

    #[error("sign-in callback state mismatch")]
    StateMismatch,

    #[error("callback input is missing authorization code")]
    MissingCode,

    #[error("reconnected sign-in belongs to a different account")]
    WrongAccount,

    #[error("reconnect unavailable for account '{0}'")]
    ReconnectUnavailable(String),

    #[error("too many active sign-in attempts")]
    TooManyAttempts,

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("vendor oauth error: {0}")]
    Vendor(String),

    #[error("oauth lock poisoned")]
    LockPoisoned,
}

struct SignInAttempt {
    vendor: Vendor,
    label: String,
    state: String,
    redirect_uri: String,
    pkce_verifier: SecretString,
    expires_at: i64,
    generation: u64,
    status: SignInStatus,
    reconnect_account_id: Option<String>,
    bound_account_id: Option<String>,
    loopback_callback_id: Option<String>,
    reason: Option<String>,
}

impl fmt::Debug for SignInAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignInAttempt")
            .field("vendor", &self.vendor)
            .field("label", &self.label)
            .field("pkce_verifier", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("generation", &self.generation)
            .field("status", &self.status)
            .field("reconnect_account_id", &self.reconnect_account_id)
            .finish()
    }
}

pub struct OAuthManager {
    store: Arc<PoolStore>,
    generation: AtomicU64,
    attempts: Mutex<HashMap<String, SignInAttempt>>,
}

impl OAuthManager {
    pub fn new(store: Arc<PoolStore>) -> Self {
        Self {
            store,
            generation: AtomicU64::new(1),
            attempts: Mutex::new(HashMap::new()),
        }
    }

    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub async fn start_sign_in(
        &self,
        req: StartSignInReq,
        adapter: &dyn VendorAdapter,
        now: i64,
    ) -> Result<StartSignInRes, OAuthError> {
        let label = self.validate_start_request(&req, now).await?;
        let state = generate_csprng_hex(24)?;
        let redirect_uri = req
            .redirect_uri
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_redirect_uri(req.vendor).to_owned());
        let started = adapter
            .start_oauth(StartOAuthReq {
                redirect_uri: redirect_uri.clone(),
                state: state.clone(),
            })
            .await
            .map_err(|e| OAuthError::Vendor(e.to_string()))?;
        let attempt_id = format!("attempt_{}", generate_csprng_hex(12)?);
        let expires_at = now.saturating_add(DEFAULT_OAUTH_EXPIRY_SECS);
        let generation = self.generation.load(Ordering::SeqCst);
        let attempt = SignInAttempt {
            vendor: req.vendor,
            label,
            state: started.state,
            redirect_uri,
            pkce_verifier: started.pkce_verifier,
            expires_at,
            generation,
            status: SignInStatus::Pending,
            reconnect_account_id: req.reconnect_account_id.clone(),
            bound_account_id: None,
            loopback_callback_id: req.loopback_callback_id,
            reason: None,
        };
        let mut attempts = self.attempts.lock().map_err(|_| OAuthError::LockPoisoned)?;
        prune_expired_attempts(&mut attempts, now);
        if attempts.len() >= MAX_ATTEMPTS {
            return Err(OAuthError::TooManyAttempts);
        }
        attempts.insert(attempt_id.clone(), attempt);
        Ok(StartSignInRes {
            attempt_id,
            vendor: req.vendor,
            auth_url: started.auth_url,
            expires_at,
            reconnect_account_id: req.reconnect_account_id,
        })
    }

    pub async fn submit_callback(
        &self,
        req: SubmitCallbackReq,
        adapter: &dyn VendorAdapter,
        now: i64,
    ) -> Result<SignInStatusRes, OAuthError> {
        let (code, parsed_state) = parse_callback_input(&req.input)?;
        let snapshot = self.prepare_exchange(&req.attempt_id, parsed_state.as_deref(), now)?;
        let exchanged = adapter
            .exchange_oauth(ExchangeOAuthReq {
                code: SecretString::new(code),
                redirect_uri: snapshot.redirect_uri.clone(),
                pkce_verifier: snapshot.pkce_verifier.clone(),
                state: snapshot.state.clone(),
            })
            .await
            .map_err(|e| {
                eprintln!(
                    "[{PLUGIN_ID}][warn] {} sign-in code exchange failed: {e}",
                    snapshot.vendor.as_str()
                );
                self.reopen_attempt(
                    &req.attempt_id,
                    e.to_string(),
                    OAuthError::Vendor(e.to_string()),
                )
            })?;
        self.finalize_exchange(&req.attempt_id, snapshot, exchanged, now)
            .await
    }

    pub fn attempt_vendor(&self, attempt_id: &str) -> Result<Vendor, OAuthError> {
        let attempts = self.attempts.lock().map_err(|_| OAuthError::LockPoisoned)?;
        attempts
            .get(attempt_id)
            .map(|a| a.vendor)
            .ok_or_else(|| OAuthError::AttemptNotFound(attempt_id.to_owned()))
    }

    pub fn poll_status(&self, attempt_id: &str, now: i64) -> Result<SignInStatusRes, OAuthError> {
        let mut attempts = self.attempts.lock().map_err(|_| OAuthError::LockPoisoned)?;
        let current_gen = self.generation.load(Ordering::SeqCst);
        let attempt = attempts
            .get_mut(attempt_id)
            .ok_or_else(|| OAuthError::AttemptNotFound(attempt_id.to_owned()))?;
        if attempt.status == SignInStatus::Pending {
            if attempt.generation != current_gen {
                attempt.status = SignInStatus::Failed;
                attempt.reason = Some("generation_changed".to_owned());
            } else if now >= attempt.expires_at {
                attempt.status = SignInStatus::Expired;
            }
        }
        Ok(SignInStatusRes {
            attempt_id: attempt_id.to_owned(),
            status: attempt.status,
            account_id: attempt.bound_account_id.clone(),
            reason: attempt.reason.clone(),
        })
    }

    pub fn cancel_sign_in(&self, attempt_id: &str) -> Result<Option<String>, OAuthError> {
        let mut attempts = self.attempts.lock().map_err(|_| OAuthError::LockPoisoned)?;
        let attempt = attempts
            .get_mut(attempt_id)
            .ok_or_else(|| OAuthError::AttemptNotFound(attempt_id.to_owned()))?;
        if attempt.status == SignInStatus::Pending {
            attempt.status = SignInStatus::Cancelled;
        }
        Ok(attempt.loopback_callback_id.take())
    }

    async fn validate_start_request(
        &self,
        req: &StartSignInReq,
        now: i64,
    ) -> Result<String, OAuthError> {
        if let Some(account_id) = req.reconnect_account_id.as_deref() {
            let existing = self
                .fetch_account_summary(account_id)
                .await
                .ok_or_else(|| OAuthError::ReconnectUnavailable(account_id.to_owned()))?;
            if existing.provider_id != req.vendor.provider_id()
                || existing.identity.trim().is_empty()
            {
                return Err(OAuthError::ReconnectUnavailable(account_id.to_owned()));
            }
            let attempts = self.attempts.lock().map_err(|_| OAuthError::LockPoisoned)?;
            let current_gen = self.generation.load(Ordering::SeqCst);
            let duplicate = attempts.values().any(|a| {
                a.reconnect_account_id.as_deref() == Some(account_id)
                    && a.generation == current_gen
                    && matches!(a.status, SignInStatus::Pending | SignInStatus::Exchanging)
                    && now < a.expires_at
            });
            if duplicate {
                return Err(OAuthError::ReconnectUnavailable(account_id.to_owned()));
            }
            return Ok(existing.label);
        }
        validate_label(&req.label)
    }

    async fn fetch_account_summary(&self, account_id: &str) -> Option<AccountSummary> {
        let ctx = self.store.context().get()?;
        let payload = Payload::json(&ListAccountsReq::default()).ok()?;
        let res: ListAccountsRes = ctx
            .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, payload)
            .await
            .ok()?
            .parse_json()
            .ok()?;
        res.accounts.into_iter().find(|a| a.id == account_id)
    }

    async fn upsert_account_summary(&self, req: UpsertAccountReq) -> Result<(), OAuthError> {
        let Some(ctx) = self.store.context().get() else {
            return Ok(());
        };
        let payload = Payload::json(&req).map_err(|e| OAuthError::Store(StoreError::Storage(e)))?;
        let _ = ctx
            .call_service(ACCOUNTS_SERVICE, UPSERT_ACCOUNT, payload)
            .await
            .map_err(|e| OAuthError::Store(StoreError::Storage(e)))?;
        Ok(())
    }

    fn prepare_exchange(
        &self,
        attempt_id: &str,
        parsed_state: Option<&str>,
        now: i64,
    ) -> Result<ExchangeSnapshot, OAuthError> {
        let mut attempts = self.attempts.lock().map_err(|_| OAuthError::LockPoisoned)?;
        let current_gen = self.generation.load(Ordering::SeqCst);
        let attempt = attempts
            .get_mut(attempt_id)
            .ok_or_else(|| OAuthError::AttemptNotFound(attempt_id.to_owned()))?;
        if attempt.status != SignInStatus::Pending {
            return Err(OAuthError::AttemptInactive);
        }
        if attempt.generation != current_gen {
            attempt.status = SignInStatus::Failed;
            attempt.reason = Some("generation_changed".to_owned());
            return Err(OAuthError::AttemptInactive);
        }
        if now >= attempt.expires_at {
            attempt.status = SignInStatus::Expired;
            return Err(OAuthError::AttemptExpired);
        }
        if let Some(state) = parsed_state
            && state != attempt.state
        {
            return Err(OAuthError::StateMismatch);
        }
        attempt.status = SignInStatus::Exchanging;
        Ok(ExchangeSnapshot {
            vendor: attempt.vendor,
            label: attempt.label.clone(),
            redirect_uri: attempt.redirect_uri.clone(),
            pkce_verifier: attempt.pkce_verifier.clone(),
            state: attempt.state.clone(),
            reconnect_account_id: attempt.reconnect_account_id.clone(),
            generation: attempt.generation,
        })
    }

    async fn finalize_exchange(
        &self,
        attempt_id: &str,
        snapshot: ExchangeSnapshot,
        exchanged: crate::vendor::ExchangeOAuthRes,
        now: i64,
    ) -> Result<SignInStatusRes, OAuthError> {
        if snapshot.generation != self.generation.load(Ordering::SeqCst) {
            return Err(self.fail_attempt(
                attempt_id,
                "generation_changed".to_owned(),
                OAuthError::AttemptInactive,
            ));
        }
        let account_id = self
            .persist_oauth_account(attempt_id, snapshot, exchanged, now)
            .await?;
        let mut attempts = self.attempts.lock().map_err(|_| OAuthError::LockPoisoned)?;
        if let Some(attempt) = attempts.get_mut(attempt_id) {
            attempt.status = SignInStatus::Connected;
            attempt.bound_account_id = Some(account_id.clone());
            attempt.reason = None;
        }
        Ok(SignInStatusRes {
            attempt_id: attempt_id.to_owned(),
            status: SignInStatus::Connected,
            account_id: Some(account_id),
            reason: None,
        })
    }

    async fn persist_oauth_account(
        &self,
        attempt_id: &str,
        snapshot: ExchangeSnapshot,
        exchanged: crate::vendor::ExchangeOAuthRes,
        _now: i64,
    ) -> Result<String, OAuthError> {
        if let Some(target_id) = snapshot.reconnect_account_id {
            return self
                .reconnect_account(attempt_id, target_id, snapshot.vendor, exchanged)
                .await;
        }
        let new_id = generate_opaque_id("acc");
        self.store
            .put_credentials(&new_id, exchanged.grant, exchanged.vendor_meta_json)
            .await?;
        self.upsert_account_summary(UpsertAccountReq {
            id: new_id.clone(),
            provider_id: snapshot.vendor.provider_id().to_owned(),
            label: snapshot.label,
            identity: exchanged.identity,
            state: AccountState::Active,
            reason: None,
        })
        .await?;
        Ok(new_id)
    }

    async fn reconnect_account(
        &self,
        attempt_id: &str,
        target_id: String,
        vendor: Vendor,
        exchanged: crate::vendor::ExchangeOAuthRes,
    ) -> Result<String, OAuthError> {
        let lock = self.store.account_lock(&target_id)?;
        let _guard = lock.lock().await;
        let existing = self
            .fetch_account_summary(&target_id)
            .await
            .ok_or_else(|| {
                self.fail_attempt(
                    attempt_id,
                    "not_found".to_owned(),
                    OAuthError::Store(StoreError::NotFound(target_id.clone())),
                )
            })?;
        if !identities_match(&existing.identity, &exchanged.identity) {
            return Err(self.fail_attempt(
                attempt_id,
                "wrong_account".to_owned(),
                OAuthError::WrongAccount,
            ));
        }
        self.store
            .put_credentials(&target_id, exchanged.grant, exchanged.vendor_meta_json)
            .await?;
        let identity = if existing.identity.trim().is_empty() {
            exchanged.identity
        } else {
            existing.identity
        };
        self.upsert_account_summary(UpsertAccountReq {
            id: target_id.clone(),
            provider_id: vendor.provider_id().to_owned(),
            label: existing.label,
            identity,
            state: AccountState::Active,
            reason: None,
        })
        .await?;
        Ok(target_id)
    }

    fn reopen_attempt(&self, attempt_id: &str, reason: String, err: OAuthError) -> OAuthError {
        if let Ok(mut attempts) = self.attempts.lock()
            && let Some(attempt) = attempts.get_mut(attempt_id)
        {
            attempt.status = SignInStatus::Pending;
            attempt.reason = Some(reason);
        }
        err
    }

    fn fail_attempt(&self, attempt_id: &str, reason: String, err: OAuthError) -> OAuthError {
        if let Ok(mut attempts) = self.attempts.lock()
            && let Some(attempt) = attempts.get_mut(attempt_id)
        {
            attempt.status = SignInStatus::Failed;
            attempt.reason = Some(reason);
        }
        err
    }
}

struct ExchangeSnapshot {
    vendor: Vendor,
    label: String,
    redirect_uri: String,
    pkce_verifier: SecretString,
    state: String,
    reconnect_account_id: Option<String>,
    generation: u64,
}

pub fn validate_label(raw: &str) -> Result<String, OAuthError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if !(1..=128).contains(&len)
        || trimmed.contains('@')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return Err(OAuthError::InvalidLabel);
    }
    Ok(trimmed.to_owned())
}

pub fn parse_callback_input(raw: &str) -> Result<(String, Option<String>), OAuthError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(OAuthError::MissingCode);
    }
    if let Some((_, query)) = trimmed.split_once('?') {
        let query_only = query.split('#').next().unwrap_or(query);
        let mut code = None;
        let mut state = None;
        for pair in query_only.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "code" && !v.is_empty() {
                    code = Some(percent_decode(v));
                } else if k == "state" && !v.is_empty() {
                    state = Some(percent_decode(v));
                }
            }
        }
        let code = code.ok_or(OAuthError::MissingCode)?;
        let state = state.ok_or(OAuthError::StateMismatch)?;
        return Ok((code, Some(state)));
    }
    if let Some((code, state)) = trimmed.split_once('#') {
        if code.trim().is_empty() {
            return Err(OAuthError::MissingCode);
        }
        let st = if state.trim().is_empty() {
            None
        } else {
            Some(state.trim().to_owned())
        };
        return Ok((code.trim().to_owned(), st));
    }
    Ok((trimmed.to_owned(), None))
}

pub async fn start_loopback_via_ctx(
    ctx: &Context,
    path: Option<String>,
) -> Result<StartLoopbackRes, KernelError> {
    let input = Payload::json(&StartLoopbackReq { path })?;
    let out = ctx
        .call_service(services::BROWSER_AUTH, "start_loopback", input)
        .await?;
    out.parse_json()
}

pub async fn open_url_via_ctx(ctx: &Context, url: String) -> Result<(), KernelError> {
    let input = Payload::json(&OpenUrlReq { url })?;
    let _ = ctx
        .call_service(services::BROWSER_AUTH, "open_url", input)
        .await?;
    Ok(())
}

pub async fn await_loopback_via_ctx(
    ctx: &Context,
    callback_id: String,
    timeout_ms: Option<u64>,
) -> Result<AwaitLoopbackRes, KernelError> {
    let input = Payload::json(&AwaitLoopbackReq {
        callback_id,
        timeout_ms,
    })?;
    let out = ctx
        .call_service(services::BROWSER_AUTH, "await_loopback", input)
        .await?;
    out.parse_json()
}

pub async fn cancel_loopback_via_ctx(
    ctx: &Context,
    callback_id: String,
) -> Result<(), KernelError> {
    let input = Payload::json(&CancelLoopbackReq { callback_id })?;
    let _ = ctx
        .call_service(services::BROWSER_AUTH, "cancel_loopback", input)
        .await?;
    Ok(())
}

fn default_redirect_uri(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => DEFAULT_CLAUDE_REDIRECT_URI,
        Vendor::Codex => DEFAULT_CODEX_REDIRECT_URI,
        Vendor::OpenCodeGo => DEFAULT_CODEX_REDIRECT_URI,
    }
}

fn prune_expired_attempts(attempts: &mut HashMap<String, SignInAttempt>, now: i64) {
    attempts.retain(|_, a| now < a.expires_at.saturating_add(DEFAULT_OAUTH_EXPIRY_SECS));
}

fn generate_csprng_hex(num_bytes: usize) -> Result<String, OAuthError> {
    use std::io::Read;

    let mut raw = vec![0_u8; num_bytes];
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| OAuthError::Vendor(format!("open /dev/urandom: {e}")))?;
    file.read_exact(&mut raw)
        .map_err(|e| OAuthError::Vendor(format!("read /dev/urandom: {e}")))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(num_bytes * 2);
    for b in raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

pub(crate) fn generate_opaque_id(prefix: &str) -> String {
    let seq = ATTEMPT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let digest = Sha256::digest(format!("{prefix}|{seq}|{nanos}").as_bytes());
    let mut hex = String::with_capacity(24);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in &digest[..12] {
        hex.push(HEX[(b >> 4) as usize] as char);
        hex.push(HEX[(b & 0x0f) as usize] as char);
    }
    format!("{prefix}_{hex}")
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
