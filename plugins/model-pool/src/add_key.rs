use nacho_kernel::{KernelError, Payload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::oauth::generate_opaque_id;
use crate::quota::now_unix_secs;
use crate::store::{
    AccountRecord, NewAccount, PoolStore, ReconnectRequest, SecretString, StoreError, TokenGrant,
    Vendor,
};
use crate::vendor::VendorError;
use crate::{DynaModelPoolPlugin, quota_to_kernel_err, store_to_kernel_err};

#[derive(Deserialize)]
pub struct AddKeyReq {
    pub vendor: Vendor,
    pub key: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddKeyRes {
    pub account_id: String,
}

impl DynaModelPoolPlugin {
    pub(crate) async fn handle_add_key(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AddKeyReq = input.parse_json()?;
        let res = self
            .add_key(req.vendor, &req.key, req.label.as_deref())
            .await?;
        Payload::json(&res)
    }

    pub(crate) async fn add_key(
        &self,
        vendor: Vendor,
        key: &str,
        label: Option<&str>,
    ) -> Result<AddKeyRes, KernelError> {
        if vendor != Vendor::OpenCodeGo {
            return Err(KernelError::plugin(
                "invalid_vendor",
                format!("keys are added for OpenCode Go, not for {vendor:?}"),
            ));
        }
        let key = key.trim();
        if key.is_empty() {
            return Err(KernelError::plugin("invalid_key", "the key is empty"));
        }
        let adapter = self.adapter_for(vendor)?;
        let now = now_unix_secs();
        let new = key_account(key, label);
        let reading = adapter
            .fetch_usage(&new.clone().staged(now))
            .await
            .map_err(|err| rejected_key(&err, key))?;
        let account = save_key(self.store(), new, now)
            .await
            .map_err(store_to_kernel_err)?;
        self.quota
            .publish_reading(&account.id, reading)
            .map_err(quota_to_kernel_err)?;
        Ok(AddKeyRes {
            account_id: account.id,
        })
    }
}

pub(crate) fn key_identity(key: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(key.as_bytes());
    let mut out = String::with_capacity(16);
    for &byte in &digest[..8] {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn key_account(key: &str, label: Option<&str>) -> NewAccount {
    NewAccount {
        id: generate_opaque_id("acc"),
        vendor: Vendor::OpenCodeGo,
        label: label
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map_or_else(|| key_label(key), str::to_owned),
        identity: key_identity(key),
        grant: TokenGrant {
            access_token: SecretString::new(key),
            refresh_token: SecretString::new(""),
            expires_at: i64::MAX,
        },
        vendor_meta_json: "{}".to_owned(),
    }
}

fn key_label(key: &str) -> String {
    if key.chars().count() < 8 {
        return "OpenCode Go · key".to_owned();
    }
    let ending: String = key.chars().skip(key.chars().count() - 4).collect();
    format!("OpenCode Go · key ending {ending}")
}

fn rejected_key(err: &VendorError, key: &str) -> KernelError {
    match err {
        VendorError::HttpStatus {
            status: 401 | 403, ..
        } => KernelError::plugin(
            "invalid_key",
            "OpenCode Go didn't accept that key. Check the key and try again.",
        ),
        VendorError::Network(_)
        | VendorError::HttpStatus {
            status: 500..=599, ..
        } => KernelError::plugin(
            "network_error",
            "Couldn't reach OpenCode Go to check that key. Try again.",
        ),
        other => {
            let reason = other.to_string().replace(key, "[REDACTED]");
            KernelError::plugin(
                "invalid_key",
                format!("OpenCode Go didn't accept that key: {reason}"),
            )
        }
    }
}

async fn save_key(
    store: &PoolStore,
    new: NewAccount,
    now: i64,
) -> Result<AccountRecord, StoreError> {
    let existing = store
        .list_accounts(Some(new.vendor))?
        .into_iter()
        .find(|account| account.identity == new.identity);
    if let Some(existing) = existing {
        let req = ReconnectRequest {
            id: existing.id,
            expected_identity: new.identity,
            grant: new.grant,
            vendor_meta_json: Some(new.vendor_meta_json),
            now,
        };
        return store.reconnect_account(req).await;
    }
    let id = new.id.clone();
    store.stage_account(new, now).await?;
    store.activate_account(&id, now).await
}
