use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountState, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
    ReservedAccountId, UPSERT_ACCOUNT, UpsertAccountReq, validate_account_write_id,
};
use nacho_contracts::providers::ProviderErrorKind;
use nacho_kernel::{KernelError, Payload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::oauth::generate_opaque_id;
use crate::store::{SecretString, TokenGrant, Vendor};
use crate::vendor::VendorError;
use crate::{DynaModelPoolPlugin, store_to_kernel_err};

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
        let identity = key_identity(key);
        let grant = TokenGrant {
            access_token: SecretString::new(key),
            refresh_token: SecretString::new(""),
            expires_at: i64::MAX,
        };
        adapter
            .verify_key(&grant.access_token)
            .await
            .map_err(|err| rejected_key(&err, key))?;
        let account_id = if let Some(existing_id) = self.find_existing_key_account(&identity).await
        {
            validate_account_write_id(&existing_id).map_err(|err| {
                KernelError::plugin(
                    ReservedAccountId::CODE,
                    format!("{err} Use a different key to add a new account."),
                )
            })?;
            existing_id
        } else {
            generate_opaque_id("acc")
        };
        let label = label
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map_or_else(|| key_label(key), str::to_owned);
        self.store()
            .put_credentials(&account_id, grant, "{}".to_owned())
            .await
            .map_err(store_to_kernel_err)?;
        self.upsert_account_metadata(UpsertAccountReq {
            id: account_id.clone(),
            provider_id: vendor.provider_id().to_owned(),
            label,
            identity,
            state: AccountState::Active,
            reason: None,
        })
        .await?;
        if let Some(ctx) = self.ctx.get() {
            crate::usage_sync::sync_account_by_id(&ctx, &self.store, &account_id).await;
        }
        Ok(AddKeyRes { account_id })
    }

    async fn find_existing_key_account(&self, identity: &str) -> Option<String> {
        let ctx = self.ctx.get()?;
        let req = ListAccountsReq {
            provider_id: Some(Vendor::OpenCodeGo.provider_id().to_owned()),
        };
        let payload = Payload::json(&req).ok()?;
        let res: ListAccountsRes = ctx
            .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, payload)
            .await
            .ok()?
            .parse_json()
            .ok()?;
        res.accounts
            .into_iter()
            .find(|a| a.identity == identity)
            .map(|a| a.id)
    }

    pub(crate) async fn upsert_account_metadata(
        &self,
        req: UpsertAccountReq,
    ) -> Result<(), KernelError> {
        let Some(ctx) = self.ctx.get() else {
            return Ok(());
        };
        let _ = ctx
            .call_service(ACCOUNTS_SERVICE, UPSERT_ACCOUNT, Payload::json(&req)?)
            .await?;
        Ok(())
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

fn key_label(key: &str) -> String {
    if key.chars().count() < 8 {
        return "OpenCode Go · key".to_owned();
    }
    let ending: String = key.chars().skip(key.chars().count() - 4).collect();
    format!("OpenCode Go · key ending {ending}")
}

fn rejected_key(err: &VendorError, key: &str) -> KernelError {
    if let VendorError::HttpStatus { status, .. } = err
        && let Some(kind) = ProviderErrorKind::from_status(*status)
    {
        return match kind {
            ProviderErrorKind::AuthExpired => KernelError::plugin(
                "invalid_key",
                "OpenCode Go didn't accept that key. Check the key and try again.",
            ),
            ProviderErrorKind::RateLimited => KernelError::plugin(
                kind.code(),
                "OpenCode Go is limiting key checks right now. Wait a moment and try again.",
            ),
        };
    }
    match err {
        VendorError::Network(_)
        | VendorError::HttpStatus {
            status: 408 | 500..=599,
            ..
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
