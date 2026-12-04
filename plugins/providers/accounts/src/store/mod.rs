mod keys;
mod writes;

use std::collections::HashMap;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use dyna_accounts_contracts::{AccountState, AccountSummary};
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use nacho_kernel::{KernelError, Payload};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::context_cell::ContextCell;
use keys::{StoredAffinity, parse_entries};

pub const NAMESPACE: &str = "dyna_accounts";
pub(super) const MIGRATED_MODEL_POOL_KEY: &str = "meta:migrated_model_pool";
pub(super) const MIGRATED_ACP_AGENT_KEY: &str = "meta:migrated_acp_agent";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredLimit {
    pub until: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseIdentity {
    pub updated_at: i64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub identity: String,
    pub created_at: i64,
    pub state: AccountState,
    pub reason: Option<String>,
    pub updated_at: i64,
}

impl AccountRecord {
    pub fn summary(&self) -> AccountSummary {
        AccountSummary {
            id: self.id.clone(),
            provider_id: self.provider_id.clone(),
            label: self.label.clone(),
            identity: self.identity.clone(),
            state: self.state,
            reason: self.reason.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("account '{0}' not found")]
    NotFound(String),

    #[error("account '{account_id}' does not belong to provider '{provider_id}'")]
    ProviderMismatch {
        account_id: String,
        provider_id: String,
    },

    #[error("{0}")]
    StateConflict(String),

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
    affinity: HashMap<(String, String), StoredAffinity>,
    preferred: HashMap<String, String>,
    limits: HashMap<String, StoredLimit>,
    migrated_model_pool: bool,
    migrated_acp_agent: bool,
}

pub struct AccountStore {
    ctx: ContextCell,
    published: RwLock<StoreState>,
    lifecycle_write: AsyncMutex<()>,
}

impl AccountStore {
    pub fn new(ctx: ContextCell) -> Self {
        Self {
            ctx,
            published: RwLock::new(StoreState::default()),
            lifecycle_write: AsyncMutex::new(()),
        }
    }

    pub fn context(&self) -> &ContextCell {
        &self.ctx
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

    pub fn is_migrated_model_pool(&self) -> Result<bool, StoreError> {
        Ok(self.read()?.migrated_model_pool)
    }

    pub fn is_migrated_acp_agent(&self) -> Result<bool, StoreError> {
        Ok(self.read()?.migrated_acp_agent)
    }

    pub fn get_account(&self, id: &str) -> Result<Option<AccountRecord>, StoreError> {
        Ok(self.read()?.accounts.get(id).cloned())
    }

    pub fn list_accounts(
        &self,
        provider_id: Option<&str>,
    ) -> Result<Vec<AccountRecord>, StoreError> {
        let state = self.read()?;
        let mut out: Vec<AccountRecord> = state
            .accounts
            .values()
            .filter(|acc| provider_id.is_none_or(|p| acc.provider_id == p))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn list_summaries(
        &self,
        provider_id: Option<&str>,
    ) -> Result<Vec<AccountSummary>, StoreError> {
        Ok(self
            .list_accounts(provider_id)?
            .iter()
            .map(AccountRecord::summary)
            .collect())
    }

    pub fn get_session_affinity(
        &self,
        session_id: &str,
        provider_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let state = self.read()?;
        Ok(state
            .affinity
            .get(&(session_id.to_owned(), provider_id.to_owned()))
            .map(|pinned| pinned.account_id.clone()))
    }

    pub fn get_preference(&self, provider_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self.read()?.preferred.get(provider_id).cloned())
    }

    pub fn get_limit(&self, account_id: &str) -> Result<Option<StoredLimit>, StoreError> {
        Ok(self.read()?.limits.get(account_id).cloned())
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
