use dyna_accounts_contracts::{AccountState, ImportAccountsReq, UpsertAccountReq};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvPutReq};
use nacho_kernel::Payload;
use serde_json::{Value, json};

use super::keys::{
    StoredAccount, StoredAffinity, StoredState, account_key, affinity_key, cascade_keys, limit_key,
    preferred_key, state_key, to_value,
};
use super::{
    AccountRecord, AccountStore, MIGRATED_ACP_AGENT_KEY, MIGRATED_MODEL_POOL_KEY, NAMESPACE,
    PauseIdentity, StoreError, StoredLimit, not_found,
};

impl AccountStore {
    pub async fn upsert_account(
        &self,
        req: UpsertAccountReq,
        now: i64,
    ) -> Result<AccountRecord, StoreError> {
        let _guard = self.lifecycle_write.lock().await;
        let created_at = self
            .get_account(&req.id)?
            .map_or(now, |existing| existing.created_at);
        let record = AccountRecord {
            id: req.id,
            provider_id: req.provider_id,
            label: req.label,
            identity: req.identity,
            created_at,
            state: req.state,
            reason: req.reason,
            updated_at: now,
        };
        self.write_account(&record).await?;
        self.replace(record)
    }

    pub async fn put_record(&self, record: AccountRecord) -> Result<AccountRecord, StoreError> {
        let _guard = self.lifecycle_write.lock().await;
        self.write_account(&record).await?;
        self.replace(record)
    }

    pub async fn set_account_state(
        &self,
        account_id: &str,
        state: AccountState,
        reason: Option<String>,
        now: i64,
    ) -> Result<AccountRecord, StoreError> {
        let _guard = self.lifecycle_write.lock().await;
        let current = self
            .get_account(account_id)?
            .ok_or_else(|| not_found(account_id))?;
        let updated = AccountRecord {
            state,
            reason,
            updated_at: now,
            ..current
        };
        self.write_state(&updated).await?;
        self.replace(updated)
    }

    pub async fn resume_quarantined(
        &self,
        account_id: &str,
        expected: &PauseIdentity,
        now: i64,
        clear_runtime: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<AccountRecord, StoreError> {
        let _guard = self.lifecycle_write.lock().await;
        let current = self
            .get_account(account_id)?
            .ok_or_else(|| not_found(account_id))?;
        verify_quarantined_pause(&current, expected)?;
        self.clear_limit(account_id).await?;
        clear_runtime()?;
        let updated = AccountRecord {
            state: AccountState::Active,
            reason: None,
            updated_at: now,
            ..current
        };
        self.write_state(&updated).await?;
        self.replace(updated)
    }

    pub async fn delete_account(&self, id: &str) -> Result<AccountRecord, StoreError> {
        let _guard = self.lifecycle_write.lock().await;
        let removed = self.get_account(id)?.ok_or_else(|| not_found(id))?;
        self.delete(&account_key(id)).await?;
        self.delete(&state_key(id)).await?;
        self.delete(&limit_key(id)).await?;
        let cascades = {
            let mut state = self.write()?;
            state.accounts.remove(id);
            state.limits.remove(id);
            let cascades = cascade_keys(&state, id);
            state.affinity.retain(|_, pinned| pinned.account_id != id);
            state.preferred.retain(|_, preferred| preferred != id);
            cascades
        };
        for key in cascades {
            let _ = self.delete(&key).await;
        }
        Ok(removed)
    }

    pub async fn set_session_affinity(
        &self,
        session_id: &str,
        provider_id: &str,
        account_id: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let account = self
            .get_account(account_id)?
            .ok_or_else(|| not_found(account_id))?;
        if account.provider_id != provider_id {
            return Err(StoreError::ProviderMismatch {
                account_id: account_id.to_owned(),
                provider_id: provider_id.to_owned(),
            });
        }
        let pinned = StoredAffinity {
            account_id: account_id.to_owned(),
            pinned_at: now,
        };
        self.put(&affinity_key(session_id, provider_id), &to_value(&pinned)?)
            .await?;
        self.write()?
            .affinity
            .insert((session_id.to_owned(), provider_id.to_owned()), pinned);
        Ok(())
    }

    pub async fn clear_session_affinity(
        &self,
        session_id: &str,
        provider_id: &str,
    ) -> Result<(), StoreError> {
        self.delete(&affinity_key(session_id, provider_id)).await?;
        self.write()?
            .affinity
            .remove(&(session_id.to_owned(), provider_id.to_owned()));
        Ok(())
    }

    pub async fn clear_session(&self, session_id: &str) -> Result<(), StoreError> {
        let providers: Vec<String> = self
            .read()?
            .affinity
            .keys()
            .filter(|(session, _)| session == session_id)
            .map(|(_, provider_id)| provider_id.clone())
            .collect();
        for provider_id in providers {
            self.clear_session_affinity(session_id, &provider_id)
                .await?;
        }
        Ok(())
    }

    pub async fn set_preference(
        &self,
        provider_id: &str,
        account_id: &str,
    ) -> Result<(), StoreError> {
        let account = self
            .get_account(account_id)?
            .ok_or_else(|| not_found(account_id))?;
        if account.provider_id != provider_id {
            return Err(StoreError::ProviderMismatch {
                account_id: account_id.to_owned(),
                provider_id: provider_id.to_owned(),
            });
        }
        self.put(
            &preferred_key(provider_id),
            &Value::String(account_id.to_owned()),
        )
        .await?;
        self.write()?
            .preferred
            .insert(provider_id.to_owned(), account_id.to_owned());
        Ok(())
    }

    pub async fn clear_preference(&self, provider_id: &str) -> Result<(), StoreError> {
        self.delete(&preferred_key(provider_id)).await?;
        self.write()?.preferred.remove(provider_id);
        Ok(())
    }

    pub async fn set_limit(&self, account_id: &str, limit: StoredLimit) -> Result<(), StoreError> {
        if self.get_account(account_id)?.is_none() {
            return Err(not_found(account_id));
        }
        self.put(&limit_key(account_id), &to_value(&limit)?).await?;
        self.write()?.limits.insert(account_id.to_owned(), limit);
        Ok(())
    }

    pub async fn clear_limit(&self, account_id: &str) -> Result<(), StoreError> {
        self.delete(&limit_key(account_id)).await?;
        self.write()?.limits.remove(account_id);
        Ok(())
    }

    pub async fn import_accounts(&self, req: ImportAccountsReq) -> Result<(), StoreError> {
        for entry in req.accounts {
            let record = AccountRecord {
                id: entry.id,
                provider_id: entry.provider_id,
                label: entry.label,
                identity: entry.identity,
                created_at: entry.updated_at,
                state: entry.state,
                reason: entry.reason,
                updated_at: entry.updated_at,
            };
            self.put_record(record).await?;
        }
        for pref in req.preferences {
            if let Some(account) = self.get_account(&pref.account_id)?
                && account.provider_id == pref.provider_id
            {
                self.set_preference(&pref.provider_id, &pref.account_id)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn mark_migrated_model_pool(&self) -> Result<(), StoreError> {
        self.put(MIGRATED_MODEL_POOL_KEY, &json!(true)).await?;
        self.write()?.migrated_model_pool = true;
        Ok(())
    }

    pub async fn mark_migrated_acp_agent(&self) -> Result<(), StoreError> {
        self.put(MIGRATED_ACP_AGENT_KEY, &json!(true)).await?;
        self.write()?.migrated_acp_agent = true;
        Ok(())
    }

    async fn write_account(&self, record: &AccountRecord) -> Result<(), StoreError> {
        self.put(
            &account_key(&record.id),
            &to_value(&StoredAccount {
                id: record.id.clone(),
                provider_id: record.provider_id.clone(),
                label: record.label.clone(),
                identity: record.identity.clone(),
                created_at: record.created_at,
            })?,
        )
        .await?;
        self.write_state(record).await
    }

    async fn write_state(&self, record: &AccountRecord) -> Result<(), StoreError> {
        let state = StoredState {
            state: record.state,
            reason: record.reason.clone(),
            updated_at: record.updated_at,
        };
        self.put(&state_key(&record.id), &to_value(&state)?).await
    }

    async fn put(&self, key: &str, value: &Value) -> Result<(), StoreError> {
        let ctx = self.ctx.get().ok_or(StoreError::NotMounted)?;
        let req = KvPutReq {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
            value: value.clone(),
        };
        ctx.call_service(services::STORAGE, "kv_put", Payload::json(&req)?)
            .await?;
        Ok(())
    }

    pub(super) async fn delete(&self, key: &str) -> Result<(), StoreError> {
        let ctx = self.ctx.get().ok_or(StoreError::NotMounted)?;
        let req = KvDeleteReq {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
        };
        ctx.call_service(services::STORAGE, "kv_delete", Payload::json(&req)?)
            .await?;
        Ok(())
    }

    fn replace(&self, record: AccountRecord) -> Result<AccountRecord, StoreError> {
        self.write()?
            .accounts
            .insert(record.id.clone(), record.clone());
        Ok(record)
    }
}

fn verify_quarantined_pause(
    current: &AccountRecord,
    expected: &PauseIdentity,
) -> Result<(), StoreError> {
    match current.state {
        AccountState::Quarantined => {}
        AccountState::SignInExpired => {
            return Err(StoreError::StateConflict(
                "This account is signed out. Reconnect to resume.".to_owned(),
            ));
        }
        AccountState::Staged => {
            return Err(StoreError::StateConflict(
                "This account is still being set up.".to_owned(),
            ));
        }
        AccountState::Active => {
            return Err(StoreError::StateConflict(
                "This account is no longer paused.".to_owned(),
            ));
        }
    }
    if current.updated_at != expected.updated_at || current.reason != expected.reason {
        return Err(StoreError::StateConflict(
            "This account's pause state changed. Review the updated status and try again."
                .to_owned(),
        ));
    }
    Ok(())
}
