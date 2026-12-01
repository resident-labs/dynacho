mod keys;
mod writes;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use nacho_kernel::{KernelError, Payload};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::context_cell::ContextCell;
use keys::{StoredAffinity, normal_meta, parse_entries};

pub const NAMESPACE: &str = "dyna_model_pool";
pub(super) const IMPORTED_KEY: &str = "meta:imported";

#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Claude,
    Codex,
    #[serde(rename = "opencode-go")]
    OpenCodeGo,
}

impl Vendor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCodeGo => "opencode-go",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "opencode-go" => Ok(Self::OpenCodeGo),
            other => Err(StoreError::InvalidVendor(other.to_owned())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Staged,
    Active,
    Quarantined,
    SignInExpired,
}

impl AccountState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Active => "active",
            Self::Quarantined => "quarantined",
            Self::SignInExpired => "sign_in_expired",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "staged" => Ok(Self::Staged),
            "active" => Ok(Self::Active),
            "quarantined" => Ok(Self::Quarantined),
            "sign_in_expired" => Ok(Self::SignInExpired),
            other => Err(StoreError::InvalidAccountState(other.to_owned())),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TokenGrant {
    pub access_token: SecretString,
    pub refresh_token: SecretString,
    pub expires_at: i64,
}

impl fmt::Debug for TokenGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenGrant")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub id: String,
    pub vendor: Vendor,
    pub label: String,
    pub identity: String,
    pub created_at: i64,
    pub state: AccountState,
    pub grant: TokenGrant,
    pub vendor_meta_json: String,
    pub quarantine_reason: Option<String>,
    pub updated_at: i64,
}

impl fmt::Debug for AccountRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountRecord")
            .field("id", &self.id)
            .field("vendor", &self.vendor)
            .field("label", &self.label)
            .field("identity", &self.identity)
            .field("created_at", &self.created_at)
            .field("state", &self.state)
            .field("grant", &self.grant)
            .field("quarantine_reason", &self.quarantine_reason)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl AccountRecord {
    pub fn summary(&self) -> AccountSummary {
        AccountSummary {
            id: self.id.clone(),
            vendor: self.vendor,
            label: self.label.clone(),
            identity: self.identity.clone(),
            state: self.state,
            expires_at: self.grant.expires_at,
            quarantine_reason: self.quarantine_reason.clone(),
            updated_at: self.updated_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub id: String,
    pub vendor: Vendor,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    pub expires_at: i64,
    pub quarantine_reason: Option<String>,
    pub updated_at: i64,
}

#[derive(Clone)]
pub struct NewAccount {
    pub id: String,
    pub vendor: Vendor,
    pub label: String,
    pub identity: String,
    pub grant: TokenGrant,
    pub vendor_meta_json: String,
}

impl NewAccount {
    pub fn staged(self, now: i64) -> AccountRecord {
        AccountRecord {
            id: self.id,
            vendor: self.vendor,
            label: self.label,
            identity: self.identity,
            created_at: now,
            state: AccountState::Staged,
            grant: self.grant,
            vendor_meta_json: normal_meta(self.vendor_meta_json),
            quarantine_reason: None,
            updated_at: now,
        }
    }
}

impl fmt::Debug for NewAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewAccount")
            .field("id", &self.id)
            .field("vendor", &self.vendor)
            .field("label", &self.label)
            .field("identity", &self.identity)
            .field("grant", &self.grant)
            .finish()
    }
}

#[derive(Clone)]
pub struct ReconnectRequest {
    pub id: String,
    pub expected_identity: String,
    pub grant: TokenGrant,
    pub vendor_meta_json: Option<String>,
    pub now: i64,
}

impl fmt::Debug for ReconnectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReconnectRequest")
            .field("id", &self.id)
            .field("expected_identity", &self.expected_identity)
            .field("grant", &self.grant)
            .field("now", &self.now)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct QuarantineRequest {
    pub id: String,
    pub failed_access_token: SecretString,
    pub state: AccountState,
    pub reason: String,
    pub now: i64,
}

#[derive(Debug, Clone)]
pub struct ImportAccount {
    pub id: String,
    pub vendor: Vendor,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    pub grant: TokenGrant,
    pub vendor_meta_json: String,
    pub quarantine_reason: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct ImportPreference {
    pub vendor: Vendor,
    pub account_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct ImportBatch {
    pub accounts: Vec<ImportAccount>,
    pub preferences: Vec<ImportPreference>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("account '{0}' not found")]
    NotFound(String),

    #[error("account '{id}' has state '{actual}', expected '{expected}'")]
    InvalidState {
        id: String,
        expected: &'static str,
        actual: String,
    },

    #[error("account '{id}' reconnect identity mismatch")]
    IdentityMismatch { id: String },

    #[error("account '{account_id}' does not belong to vendor '{vendor}'")]
    VendorMismatch {
        account_id: String,
        vendor: &'static str,
    },

    #[error("invalid vendor '{0}'")]
    InvalidVendor(String),

    #[error("invalid account state '{0}'")]
    InvalidAccountState(String),

    #[error("the legacy account file was already imported")]
    AlreadyImported,

    #[error("storage error: {0}")]
    Storage(#[from] KernelError),

    #[error("encode error: {0}")]
    Encode(String),

    #[error("store is not mounted")]
    NotMounted,

    #[error("store lock poisoned")]
    LockPoisoned,
}

#[derive(Debug, Default)]
struct StoreState {
    accounts: HashMap<String, AccountRecord>,
    affinity: HashMap<(String, Vendor), StoredAffinity>,
    preferred: HashMap<Vendor, String>,
    imported: bool,
}

pub struct PoolStore {
    ctx: ContextCell,
    published: RwLock<StoreState>,
    account_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl PoolStore {
    pub fn new(ctx: ContextCell) -> Self {
        Self {
            ctx,
            published: RwLock::new(StoreState::default()),
            account_locks: StdMutex::new(HashMap::new()),
        }
    }

    pub fn context(&self) -> &ContextCell {
        &self.ctx
    }

    pub fn account_lock(&self, account_id: &str) -> Result<Arc<AsyncMutex<()>>, StoreError> {
        let mut locks = self
            .account_locks
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?;
        let lock = locks
            .entry(account_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())));
        Ok(Arc::clone(lock))
    }

    pub async fn load(&self) -> Result<Vec<String>, StoreError> {
        let ctx = self.ctx.get().ok_or(StoreError::NotMounted)?;
        let list = KvListReq {
            namespace: NAMESPACE.to_owned(),
            prefix: String::new(),
        };
        let res: KvListRes = ctx
            .call_service(services::STORAGE, "kv_list", Payload::json(&list)?)
            .await?
            .parse_json()?;
        let loaded = parse_entries(res.entries);
        *self.write()? = loaded.state;
        for key in loaded.orphans {
            let _ = self.delete(&key).await;
        }
        Ok(loaded.skipped)
    }
}

impl PoolStore {
    pub fn has_access_token(&self, id: &str, token: &SecretString) -> Result<bool, StoreError> {
        Ok(self
            .get_account(id)?
            .is_some_and(|record| &record.grant.access_token == token))
    }

    pub fn get_account(&self, id: &str) -> Result<Option<AccountRecord>, StoreError> {
        Ok(self.read()?.accounts.get(id).cloned())
    }

    pub fn list_accounts(&self, vendor: Option<Vendor>) -> Result<Vec<AccountRecord>, StoreError> {
        let state = self.read()?;
        let mut out: Vec<AccountRecord> = state
            .accounts
            .values()
            .filter(|acc| vendor.is_none_or(|v| acc.vendor == v))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn list_summaries(
        &self,
        vendor: Option<Vendor>,
    ) -> Result<Vec<AccountSummary>, StoreError> {
        Ok(self
            .list_accounts(vendor)?
            .iter()
            .map(AccountRecord::summary)
            .collect())
    }

    pub fn get_session_affinity(
        &self,
        session_id: &str,
        vendor: Vendor,
    ) -> Result<Option<String>, StoreError> {
        let state = self.read()?;
        Ok(state
            .affinity
            .get(&(session_id.to_owned(), vendor))
            .map(|pinned| pinned.account_id.clone()))
    }

    pub fn get_preference(&self, vendor: Vendor) -> Result<Option<String>, StoreError> {
        Ok(self.read()?.preferred.get(&vendor).cloned())
    }

    fn read(&self) -> Result<RwLockReadGuard<'_, StoreState>, StoreError> {
        self.published.read().map_err(|_| StoreError::LockPoisoned)
    }

    fn write(&self) -> Result<RwLockWriteGuard<'_, StoreState>, StoreError> {
        self.published.write().map_err(|_| StoreError::LockPoisoned)
    }
}

fn not_found(id: &str) -> StoreError {
    StoreError::NotFound(id.to_owned())
}

fn identities_match(saved: &str, incoming: &str) -> bool {
    let left = saved.trim();
    let right = incoming.trim();
    if left.is_empty() {
        return !right.is_empty();
    }
    !right.is_empty() && left.eq_ignore_ascii_case(right)
}
