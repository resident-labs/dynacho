use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvPutReq};
use nacho_kernel::Payload;
use serde_json::{Value, json};

use super::keys::{
    StoredAccount, StoredAffinity, StoredState, account_key, affinity_key, cascade_keys, grant_key,
    grant_value, meta_key, normal_meta, preferred_key, state_key, to_value,
};
use super::{
    AccountRecord, AccountState, IMPORTED_KEY, ImportAccount, ImportBatch, ImportPreference,
    NAMESPACE, NewAccount, PoolStore, QuarantineRequest, ReconnectRequest, StoreError, TokenGrant,
    Vendor, identities_match, not_found,
};

impl PoolStore {
    pub async fn stage_account(
        &self,
        new: NewAccount,
        now: i64,
    ) -> Result<AccountRecord, StoreError> {
        let record = AccountRecord {
            id: new.id,
            vendor: new.vendor,
            label: new.label,
            identity: new.identity,
            created_at: now,
            state: AccountState::Staged,
            grant: new.grant,
            vendor_meta_json: normal_meta(new.vendor_meta_json),
            quarantine_reason: None,
            updated_at: now,
        };
        self.write_account(&record).await?;
        self.write()?
            .accounts
            .insert(record.id.clone(), record.clone());
        Ok(record)
    }

    pub async fn activate_account(&self, id: &str, now: i64) -> Result<AccountRecord, StoreError> {
        let current = self.get_account(id)?.ok_or_else(|| not_found(id))?;
        if current.state != AccountState::Staged {
            return Err(StoreError::InvalidState {
                id: id.to_owned(),
                expected: AccountState::Staged.as_str(),
                actual: current.state.as_str().to_owned(),
            });
        }
        let updated = AccountRecord {
            state: AccountState::Active,
            quarantine_reason: None,
            updated_at: now,
            ..current
        };
        self.write_state(&updated).await?;
        self.replace(updated)
    }

    pub async fn save_grant(
        &self,
        id: &str,
        grant: TokenGrant,
    ) -> Result<AccountRecord, StoreError> {
        let current = self.get_account(id)?.ok_or_else(|| not_found(id))?;
        let updated = AccountRecord { grant, ..current };
        self.put(&grant_key(id), &grant_value(&updated.grant))
            .await?;
        self.replace(updated)
    }

    pub async fn update_vendor_meta(
        &self,
        id: &str,
        vendor_meta_json: String,
    ) -> Result<AccountRecord, StoreError> {
        let current = self.get_account(id)?.ok_or_else(|| not_found(id))?;
        let updated = AccountRecord {
            vendor_meta_json: normal_meta(vendor_meta_json),
            ..current
        };
        self.put(&meta_key(id), &json!(updated.vendor_meta_json))
            .await?;
        self.replace(updated)
    }

    pub async fn reconnect_account(
        &self,
        req: ReconnectRequest,
    ) -> Result<AccountRecord, StoreError> {
        let current = self
            .get_account(&req.id)?
            .ok_or_else(|| not_found(&req.id))?;
        if !identities_match(&current.identity, &req.expected_identity) {
            return Err(StoreError::IdentityMismatch { id: req.id });
        }
        let updated = AccountRecord {
            identity: if current.identity.trim().is_empty() {
                req.expected_identity
            } else {
                current.identity
            },
            state: AccountState::Active,
            grant: req.grant,
            vendor_meta_json: req
                .vendor_meta_json
                .map(normal_meta)
                .unwrap_or(current.vendor_meta_json),
            quarantine_reason: None,
            updated_at: req.now,
            ..current
        };
        self.write_account(&updated).await?;
        self.replace(updated)
    }

    pub async fn quarantine_account(
        &self,
        req: QuarantineRequest,
    ) -> Result<Option<AccountRecord>, StoreError> {
        if req.state != AccountState::Quarantined && req.state != AccountState::SignInExpired {
            return Err(StoreError::InvalidState {
                id: req.id,
                expected: "quarantined_or_sign_in_expired",
                actual: req.state.as_str().to_owned(),
            });
        }
        let current = self
            .get_account(&req.id)?
            .ok_or_else(|| not_found(&req.id))?;
        if current.grant.access_token != req.failed_access_token {
            return Ok(None);
        }
        let updated = AccountRecord {
            state: req.state,
            quarantine_reason: Some(req.reason),
            updated_at: req.now,
            ..current
        };
        self.write_state(&updated).await?;
        Ok(Some(self.replace(updated)?))
    }

    pub async fn delete_account(&self, id: &str) -> Result<(), StoreError> {
        let lock = self.account_lock(id)?;
        let _guard = lock.lock().await;
        if !self.read()?.accounts.contains_key(id) {
            return Err(not_found(id));
        }
        self.delete(&account_key(id)).await?;
        for key in [grant_key(id), state_key(id), meta_key(id)] {
            self.delete(&key).await?;
        }
        let cascades = {
            let mut state = self.write()?;
            state.accounts.remove(id);
            let cascades = cascade_keys(&state, id);
            state.affinity.retain(|_, pinned| pinned.account_id != id);
            state.preferred.retain(|_, preferred| preferred != id);
            cascades
        };
        for key in cascades {
            let _ = self.delete(&key).await;
        }
        self.account_locks
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .remove(id);
        Ok(())
    }

    pub async fn set_session_affinity(
        &self,
        session_id: &str,
        vendor: Vendor,
        account_id: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let account = self
            .get_account(account_id)?
            .ok_or_else(|| not_found(account_id))?;
        if account.vendor != vendor {
            return Err(StoreError::VendorMismatch {
                account_id: account_id.to_owned(),
                vendor: vendor.as_str(),
            });
        }
        let pinned = StoredAffinity {
            account_id: account_id.to_owned(),
            pinned_at: now,
        };
        self.put(&affinity_key(session_id, vendor), &to_value(&pinned)?)
            .await?;
        self.write()?
            .affinity
            .insert((session_id.to_owned(), vendor), pinned);
        Ok(())
    }

    pub async fn clear_session_affinity(
        &self,
        session_id: &str,
        vendor: Vendor,
    ) -> Result<(), StoreError> {
        self.delete(&affinity_key(session_id, vendor)).await?;
        self.write()?
            .affinity
            .remove(&(session_id.to_owned(), vendor));
        Ok(())
    }

    pub async fn clear_session(&self, session_id: &str) -> Result<(), StoreError> {
        let vendors: Vec<Vendor> = self
            .read()?
            .affinity
            .keys()
            .filter(|(session, _)| session == session_id)
            .map(|(_, vendor)| *vendor)
            .collect();
        for vendor in vendors {
            self.clear_session_affinity(session_id, vendor).await?;
        }
        Ok(())
    }

    pub async fn set_preference(&self, vendor: Vendor, account_id: &str) -> Result<(), StoreError> {
        let account = self
            .get_account(account_id)?
            .ok_or_else(|| not_found(account_id))?;
        if account.vendor != vendor {
            return Err(StoreError::VendorMismatch {
                account_id: account_id.to_owned(),
                vendor: vendor.as_str(),
            });
        }
        self.put(
            &preferred_key(vendor),
            &Value::String(account_id.to_owned()),
        )
        .await?;
        self.write()?
            .preferred
            .insert(vendor, account_id.to_owned());
        Ok(())
    }

    pub async fn clear_preference(&self, vendor: Vendor) -> Result<(), StoreError> {
        self.delete(&preferred_key(vendor)).await?;
        self.write()?.preferred.remove(&vendor);
        Ok(())
    }

    pub async fn import(&self, batch: ImportBatch) -> Result<(), StoreError> {
        if self.read()?.imported {
            return Err(StoreError::AlreadyImported);
        }
        let records = self.import_accounts(&batch.accounts).await?;
        let preferences = self
            .import_preferences(&batch.preferences, &records)
            .await?;
        let imported_at = records
            .iter()
            .map(|record| record.updated_at)
            .max()
            .unwrap_or(0);
        self.put(IMPORTED_KEY, &json!({ "imported_at": imported_at }))
            .await?;
        let mut state = self.write()?;
        for record in records {
            state.accounts.insert(record.id.clone(), record);
        }
        for (vendor, account_id) in preferences {
            state.preferred.insert(vendor, account_id);
        }
        state.imported = true;
        Ok(())
    }

    async fn import_accounts(
        &self,
        accounts: &[ImportAccount],
    ) -> Result<Vec<AccountRecord>, StoreError> {
        let mut records = Vec::with_capacity(accounts.len());
        for account in accounts {
            let record = AccountRecord {
                id: account.id.clone(),
                vendor: account.vendor,
                label: account.label.clone(),
                identity: account.identity.clone(),
                created_at: account.updated_at,
                state: account.state,
                grant: account.grant.clone(),
                vendor_meta_json: normal_meta(account.vendor_meta_json.clone()),
                quarantine_reason: account.quarantine_reason.clone(),
                updated_at: account.updated_at,
            };
            self.write_account(&record).await?;
            records.push(record);
        }
        Ok(records)
    }

    async fn import_preferences(
        &self,
        preferences: &[ImportPreference],
        records: &[AccountRecord],
    ) -> Result<Vec<(Vendor, String)>, StoreError> {
        let mut imported = Vec::with_capacity(preferences.len());
        for preference in preferences {
            let owned = records.iter().any(|record| {
                record.id == preference.account_id && record.vendor == preference.vendor
            });
            if !owned {
                continue;
            }
            self.put(
                &preferred_key(preference.vendor),
                &Value::String(preference.account_id.clone()),
            )
            .await?;
            imported.push((preference.vendor, preference.account_id.clone()));
        }
        Ok(imported)
    }

    async fn write_account(&self, record: &AccountRecord) -> Result<(), StoreError> {
        self.put(
            &account_key(&record.id),
            &to_value(&StoredAccount {
                id: record.id.clone(),
                vendor: record.vendor,
                label: record.label.clone(),
                identity: record.identity.clone(),
                created_at: record.created_at,
            })?,
        )
        .await?;
        self.put(&grant_key(&record.id), &grant_value(&record.grant))
            .await?;
        self.put(&meta_key(&record.id), &json!(record.vendor_meta_json))
            .await?;
        self.write_state(record).await
    }

    async fn write_state(&self, record: &AccountRecord) -> Result<(), StoreError> {
        let state = StoredState {
            state: record.state,
            reason: record.quarantine_reason.clone(),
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
