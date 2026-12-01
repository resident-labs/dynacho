mod keys;
mod writes;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub use dyna_accounts_contracts::AccountState;
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use nacho_kernel::{KernelError, Payload};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::context_cell::ContextCell;
use keys::{normal_meta, parse_entries};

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

    pub fn provider_id(self) -> &'static str {
        match self {
            Self::Claude => "anthropic",
            Self::Codex => "openai",
            Self::OpenCodeGo => "opencode-go",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "anthropic" => Ok(Self::Claude),
            "codex" | "openai" => Ok(Self::Codex),
            "opencode-go" => Ok(Self::OpenCodeGo),
            other => Err(StoreError::InvalidVendor(other.to_owned())),
        }
    }
}

pub fn parse_account_state(raw: &str) -> Result<AccountState, StoreError> {
    match raw {
        "staged" => Ok(AccountState::Staged),
        "active" => Ok(AccountState::Active),
        "quarantined" => Ok(AccountState::Quarantined),
        "sign_in_expired" => Ok(AccountState::SignInExpired),
        other => Err(StoreError::InvalidAccountState(other.to_owned())),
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
            .field("state", &self.state)
            .field("grant", &self.grant)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ImportGrant {
    pub id: String,
    pub grant: TokenGrant,
    pub vendor_meta_json: String,
    pub updated_at: i64,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("account '{0}' not found")]
    NotFound(String),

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
    grants: HashMap<String, TokenGrant>,
    metas: HashMap<String, String>,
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
        Ok(loaded.skipped)
    }

    pub fn has_access_token(&self, id: &str, token: &SecretString) -> Result<bool, StoreError> {
        Ok(self
            .read()?
            .grants
            .get(id)
            .is_some_and(|grant| &grant.access_token == token))
    }

    pub fn get_account(&self, id: &str) -> Result<Option<AccountRecord>, StoreError> {
        let state = self.read()?;
        let Some(grant) = state.grants.get(id) else {
            return Ok(None);
        };
        let meta = state
            .metas
            .get(id)
            .cloned()
            .unwrap_or_else(|| "{}".to_owned());
        Ok(Some(record_from_creds(id, grant.clone(), meta)))
    }

    pub fn is_imported(&self) -> Result<bool, StoreError> {
        Ok(self.read()?.imported)
    }

    fn read(&self) -> Result<RwLockReadGuard<'_, StoreState>, StoreError> {
        self.published.read().map_err(|_| StoreError::LockPoisoned)
    }

    fn write(&self) -> Result<RwLockWriteGuard<'_, StoreState>, StoreError> {
        self.published.write().map_err(|_| StoreError::LockPoisoned)
    }
}

fn record_from_creds(
    id: &str,
    grant: TokenGrant,
    vendor_meta_json: String,
) -> AccountRecord {
    AccountRecord {
        id: id.to_owned(),
        vendor: Vendor::Claude,
        label: String::new(),
        identity: String::new(),
        created_at: 0,
        state: AccountState::Active,
        grant,
        vendor_meta_json: normal_meta(vendor_meta_json),
        quarantine_reason: None,
        updated_at: 0,
    }
}

fn not_found(id: &str) -> StoreError {
    StoreError::NotFound(id.to_owned())
}

pub fn identities_match(saved: &str, incoming: &str) -> bool {
    let left = saved.trim();
    let right = incoming.trim();
    if left.is_empty() {
        return !right.is_empty();
    }
    !right.is_empty() && left.eq_ignore_ascii_case(right)
}
