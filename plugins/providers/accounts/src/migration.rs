use std::collections::{HashMap, HashSet};

use dyna_accounts_contracts::AccountState;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvEntry, KvListReq, KvListRes};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::Value;

use crate::store::{AccountRecord, AccountStore, StoreError, StoredLimit};

pub const MODEL_POOL_NAMESPACE: &str = "dyna_model_pool";
pub const ACP_AGENT_NAMESPACE: &str = "dyna_agent_cli";

#[derive(Debug, Deserialize)]
struct LegacyPoolAccount {
    id: String,
    vendor: String,
    label: String,
    identity: String,
    created_at: i64,
}

#[derive(Debug, Deserialize)]
struct LegacyPoolState {
    state: AccountState,
    reason: Option<String>,
    updated_at: i64,
}

#[derive(Debug, Deserialize)]
struct LegacyPoolAffinity {
    account_id: String,
    pinned_at: i64,
}

#[derive(Debug, Deserialize)]
struct LegacyAcpAccount {
    id: String,
    provider_id: String,
    label: String,
    identity: String,
    state: AccountState,
    #[serde(default)]
    state_detail: Option<String>,
    #[serde(default)]
    preferred: bool,
}

pub async fn run_migrations(
    ctx: &Context,
    store: &AccountStore,
    now_secs: i64,
) -> Result<(), StoreError> {
    if !store.is_migrated_model_pool()? {
        migrate_model_pool(ctx, store).await?;
    }
    if !store.is_migrated_acp_agent()? {
        migrate_acp_agent(ctx, store, now_secs).await?;
    }
    Ok(())
}

fn map_pool_vendor(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => Some("anthropic"),
        "codex" => Some("openai"),
        "opencode-go" => Some("opencode-go"),
        _ => None,
    }
}

#[derive(Default)]
struct PoolRaw {
    accounts: HashMap<String, LegacyPoolAccount>,
    states: HashMap<String, LegacyPoolState>,
    grants: HashSet<String>,
    preferred: Vec<(String, String, String)>,
    affinity: Vec<(String, String, String, LegacyPoolAffinity)>,
}

impl PoolRaw {
    fn parse(entries: Vec<KvEntry>) -> Self {
        let mut raw = Self::default();
        for entry in entries {
            raw.add(entry);
        }
        raw
    }

    fn add(&mut self, entry: KvEntry) {
        let Some((kind, rest)) = entry.key.split_once(':') else {
            return;
        };
        match kind {
            "account" => {
                if let Ok(acc) = serde_json::from_value(entry.value) {
                    self.accounts.insert(rest.to_owned(), acc);
                }
            }
            "state" => {
                if let Ok(st) = serde_json::from_value(entry.value) {
                    self.states.insert(rest.to_owned(), st);
                }
            }
            "grant" => {
                self.grants.insert(rest.to_owned());
            }
            "preferred" => {
                if let Some(provider_id) = map_pool_vendor(rest)
                    && let Some(account_id) = entry.value.as_str()
                {
                    self.preferred
                        .push((entry.key, provider_id.to_owned(), account_id.to_owned()));
                }
            }
            "affinity" => self.add_affinity(&entry.key, rest, entry.value),
            _ => {}
        }
    }

    fn add_affinity(&mut self, key: &str, rest: &str, value: Value) {
        let Some((session_id, vendor)) = rest.rsplit_once(':') else {
            return;
        };
        let Some(provider_id) = map_pool_vendor(vendor) else {
            return;
        };
        if let Ok(pinned) = serde_json::from_value(value) {
            self.affinity.push((
                key.to_owned(),
                session_id.to_owned(),
                provider_id.to_owned(),
                pinned,
            ));
        }
    }
}

async fn migrate_model_pool(ctx: &Context, store: &AccountStore) -> Result<(), StoreError> {
    let entries = kv_list(ctx, MODEL_POOL_NAMESPACE).await?;
    let raw = PoolRaw::parse(entries);
    let mut migrated_providers: HashMap<String, String> = HashMap::new();
    let mut keys_to_delete = Vec::new();
    for (id, acc) in &raw.accounts {
        let Some(provider_id) = map_pool_vendor(&acc.vendor) else {
            continue;
        };
        let Some(state) = raw.states.get(id) else {
            continue;
        };
        if !raw.grants.contains(id) {
            continue;
        }
        let record = AccountRecord {
            id: acc.id.clone(),
            provider_id: provider_id.to_owned(),
            label: acc.label.clone(),
            identity: acc.identity.clone(),
            created_at: acc.created_at,
            state: state.state,
            reason: state.reason.clone(),
            updated_at: state.updated_at,
        };
        store.put_record(record).await?;
        migrated_providers.insert(acc.id.clone(), provider_id.to_owned());
        keys_to_delete.push(format!("account:{id}"));
        keys_to_delete.push(format!("state:{id}"));
    }
    migrate_pool_refs(store, &raw, &migrated_providers, &mut keys_to_delete).await?;
    store.mark_migrated_model_pool().await?;
    delete_keys(ctx, MODEL_POOL_NAMESPACE, &keys_to_delete).await;
    Ok(())
}

async fn migrate_pool_refs(
    store: &AccountStore,
    raw: &PoolRaw,
    migrated: &HashMap<String, String>,
    keys_to_delete: &mut Vec<String>,
) -> Result<(), StoreError> {
    for (key, provider_id, account_id) in &raw.preferred {
        if migrated.get(account_id).map(String::as_str) == Some(provider_id.as_str()) {
            store.set_preference(provider_id, account_id).await?;
            keys_to_delete.push(key.clone());
        }
    }
    for (key, session_id, provider_id, pinned) in &raw.affinity {
        if migrated.get(&pinned.account_id).map(String::as_str) == Some(provider_id.as_str()) {
            store
                .set_session_affinity(session_id, provider_id, &pinned.account_id, pinned.pinned_at)
                .await?;
            keys_to_delete.push(key.clone());
        }
    }
    Ok(())
}

#[derive(Default)]
struct AcpRaw {
    accounts: Vec<(String, LegacyAcpAccount)>,
    avoid_until: Vec<(String, String, i64)>,
    affinity: Vec<(String, String, String)>,
}

impl AcpRaw {
    fn parse(entries: Vec<KvEntry>) -> Self {
        let mut raw = Self::default();
        for entry in entries {
            let Some((kind, rest)) = entry.key.split_once(':') else {
                continue;
            };
            match kind {
                "acct" => {
                    if let Ok(acct) = serde_json::from_value(entry.value) {
                        raw.accounts.push((entry.key, acct));
                    }
                }
                "avoid_until" => {
                    if let Some(until) = entry.value.as_i64() {
                        let id = rest.to_owned();
                        raw.avoid_until.push((entry.key, id, until));
                    }
                }
                "affinity" => {
                    if let Some(account_id) = entry.value.as_str() {
                        let session_id = rest.to_owned();
                        raw.affinity
                            .push((entry.key, session_id, account_id.to_owned()));
                    }
                }
                _ => {}
            }
        }
        raw
    }
}

async fn migrate_acp_agent(
    ctx: &Context,
    store: &AccountStore,
    now_secs: i64,
) -> Result<(), StoreError> {
    let entries = kv_list(ctx, ACP_AGENT_NAMESPACE).await?;
    let raw = AcpRaw::parse(entries);
    let mut migrated_providers: HashMap<String, String> = HashMap::new();
    let mut keys_to_delete = Vec::new();
    for (key, acct) in &raw.accounts {
        let record = AccountRecord {
            id: acct.id.clone(),
            provider_id: acct.provider_id.clone(),
            label: acct.label.clone(),
            identity: acct.identity.clone(),
            created_at: now_secs,
            state: acct.state,
            reason: acct.state_detail.clone(),
            updated_at: now_secs,
        };
        store.put_record(record).await?;
        if acct.preferred {
            store.set_preference(&acct.provider_id, &acct.id).await?;
        }
        migrated_providers.insert(acct.id.clone(), acct.provider_id.clone());
        keys_to_delete.push(key.clone());
    }
    migrate_acp_refs(
        store,
        &raw,
        &migrated_providers,
        now_secs,
        &mut keys_to_delete,
    )
    .await?;
    store.mark_migrated_acp_agent().await?;
    delete_keys(ctx, ACP_AGENT_NAMESPACE, &keys_to_delete).await;
    Ok(())
}

async fn migrate_acp_refs(
    store: &AccountStore,
    raw: &AcpRaw,
    migrated: &HashMap<String, String>,
    now_secs: i64,
    keys_to_delete: &mut Vec<String>,
) -> Result<(), StoreError> {
    for (key, account_id, until) in &raw.avoid_until {
        if migrated.contains_key(account_id) {
            if *until > now_secs {
                store
                    .set_limit(
                        account_id,
                        StoredLimit {
                            until: *until,
                            model: None,
                            observed_at: now_secs,
                        },
                    )
                    .await?;
            }
            keys_to_delete.push(key.clone());
        }
    }
    for (key, session_id, account_id) in &raw.affinity {
        if let Some(provider_id) = migrated.get(account_id) {
            store
                .set_session_affinity(session_id, provider_id, account_id, now_secs)
                .await?;
            keys_to_delete.push(key.clone());
        }
    }
    Ok(())
}

async fn kv_list(ctx: &Context, namespace: &str) -> Result<Vec<KvEntry>, StoreError> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: String::new(),
    };
    let res: KvListRes = ctx
        .call_service(services::STORAGE, "kv_list", Payload::json(&req)?)
        .await?
        .parse_json()?;
    Ok(res.entries)
}

async fn delete_keys(ctx: &Context, namespace: &str, keys: &[String]) {
    for key in keys {
        let req = KvDeleteReq {
            namespace: namespace.to_owned(),
            key: key.clone(),
        };
        if let Ok(payload) = Payload::json(&req) {
            let _: Result<Payload, KernelError> =
                ctx.call_service(services::STORAGE, "kv_delete", payload).await;
        }
    }
}
