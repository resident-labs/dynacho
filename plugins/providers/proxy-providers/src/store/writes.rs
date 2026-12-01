use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvPutReq};
use nacho_kernel::Payload;
use serde_json::{Value, json};

use super::keys::{grant_key, grant_value, meta_key, normal_meta};
use super::{
    AccountRecord, IMPORTED_KEY, ImportGrant, NAMESPACE, PoolStore, StoreError, TokenGrant,
    not_found, record_from_creds,
};

impl PoolStore {
    pub async fn put_credentials(
        &self,
        id: &str,
        grant: TokenGrant,
        vendor_meta_json: String,
    ) -> Result<AccountRecord, StoreError> {
        let meta = normal_meta(vendor_meta_json);
        self.put(&grant_key(id), &grant_value(&grant)).await?;
        self.put(&meta_key(id), &json!(meta)).await?;
        {
            let mut state = self.write()?;
            state.grants.insert(id.to_owned(), grant.clone());
            state.metas.insert(id.to_owned(), meta.clone());
        }
        Ok(record_from_creds(id, grant, meta))
    }

    pub async fn save_grant(
        &self,
        id: &str,
        grant: TokenGrant,
    ) -> Result<AccountRecord, StoreError> {
        let current = self.get_account(id)?.ok_or_else(|| not_found(id))?;
        self.put(&grant_key(id), &grant_value(&grant)).await?;
        self.write()?.grants.insert(id.to_owned(), grant.clone());
        Ok(AccountRecord { grant, ..current })
    }

    pub async fn update_vendor_meta(
        &self,
        id: &str,
        vendor_meta_json: String,
    ) -> Result<AccountRecord, StoreError> {
        let current = self.get_account(id)?.ok_or_else(|| not_found(id))?;
        let meta = normal_meta(vendor_meta_json);
        self.put(&meta_key(id), &json!(meta)).await?;
        self.write()?.metas.insert(id.to_owned(), meta.clone());
        Ok(AccountRecord {
            vendor_meta_json: meta,
            ..current
        })
    }

    pub async fn delete_credentials(&self, id: &str) -> Result<(), StoreError> {
        let lock = self.account_lock(id)?;
        let _guard = lock.lock().await;
        self.delete(&grant_key(id)).await?;
        self.delete(&meta_key(id)).await?;
        {
            let mut state = self.write()?;
            state.grants.remove(id);
            state.metas.remove(id);
        }
        self.account_locks
            .lock()
            .map_err(|_| StoreError::LockPoisoned)?
            .remove(id);
        Ok(())
    }

    pub async fn import_grants(&self, grants: &[ImportGrant]) -> Result<(), StoreError> {
        if self.read()?.imported {
            return Err(StoreError::AlreadyImported);
        }
        for item in grants {
            self.put_credentials(&item.id, item.grant.clone(), item.vendor_meta_json.clone())
                .await?;
        }
        let imported_at = grants.iter().map(|g| g.updated_at).max().unwrap_or(0);
        self.put(IMPORTED_KEY, &json!({ "imported_at": imported_at }))
            .await?;
        self.write()?.imported = true;
        Ok(())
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

    async fn delete(&self, key: &str) -> Result<(), StoreError> {
        let ctx = self.ctx.get().ok_or(StoreError::NotMounted)?;
        let req = KvDeleteReq {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
        };
        ctx.call_service(services::STORAGE, "kv_delete", Payload::json(&req)?)
            .await?;
        Ok(())
    }
}
