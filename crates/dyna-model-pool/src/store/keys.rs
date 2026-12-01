use std::collections::{HashMap, HashSet};

use nacho_contracts::storage::KvEntry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    AccountRecord, AccountState, SecretString, StoreError, StoreState, TokenGrant, Vendor,
};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StoredAccount {
    pub(super) id: String,
    pub(super) vendor: Vendor,
    pub(super) label: String,
    pub(super) identity: String,
    pub(super) created_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StoredState {
    pub(super) state: AccountState,
    pub(super) reason: Option<String>,
    pub(super) updated_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StoredGrant {
    pub(super) access_token: String,
    pub(super) refresh_token: String,
    pub(super) expires_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StoredAffinity {
    pub(super) account_id: String,
    pub(super) pinned_at: i64,
}

#[derive(Default)]
struct RawEntries {
    accounts: HashMap<String, StoredAccount>,
    grants: HashMap<String, StoredGrant>,
    states: HashMap<String, StoredState>,
    metas: HashMap<String, String>,
    pending: Vec<(String, Value)>,
    imported: bool,
    unreadable: HashSet<String>,
    orphans: Vec<String>,
}

impl RawEntries {
    fn add(&mut self, entry: KvEntry) {
        let Some((kind, rest)) = entry.key.split_once(':') else {
            self.orphans.push(entry.key);
            return;
        };
        let (kind, rest) = (kind.to_owned(), rest.to_owned());
        let value = entry.value;
        match kind.as_str() {
            "account" => keep(&mut self.accounts, &rest, value, &mut self.unreadable),
            "grant" => keep(&mut self.grants, &rest, value, &mut self.unreadable),
            "state" => keep(&mut self.states, &rest, value, &mut self.unreadable),
            "meta" if rest == "imported" => self.imported = true,
            "meta" => match value.as_str() {
                Some(meta) => {
                    self.metas.insert(rest, meta.to_owned());
                }
                None => {
                    self.unreadable.insert(rest);
                }
            },
            "preferred" | "affinity" => self.pending.push((format!("{kind}:{rest}"), value)),
            _ => self.orphans.push(format!("{kind}:{rest}")),
        }
    }

    fn into_state(mut self) -> Loaded {
        let mut loaded = Loaded {
            state: StoreState {
                imported: self.imported,
                ..StoreState::default()
            },
            ..Loaded::default()
        };
        let mut known = HashSet::new();
        for (id, account) in &self.accounts {
            if self.unreadable.contains(id) {
                continue;
            }
            if let (Some(grant), Some(account_state)) = (self.grants.get(id), self.states.get(id)) {
                let record = load_record(account, grant, account_state, self.metas.get(id));
                loaded.state.accounts.insert(record.id.clone(), record);
                known.insert(id.clone());
            }
        }
        let resident: HashSet<String> = known.union(&self.unreadable).cloned().collect();
        sweep(
            self.accounts.keys(),
            &resident,
            account_key,
            &mut self.orphans,
        );
        sweep(self.grants.keys(), &resident, grant_key, &mut self.orphans);
        sweep(self.states.keys(), &resident, state_key, &mut self.orphans);
        sweep(self.metas.keys(), &resident, meta_key, &mut self.orphans);
        for (key, value) in self.pending {
            if attach_pending(&mut loaded.state, &key, &value, &known, &self.unreadable)
                == Attach::Orphan
            {
                self.orphans.push(key);
            }
        }
        let mut skipped: Vec<String> = self.unreadable.into_iter().collect();
        skipped.sort();
        loaded.skipped = skipped;
        loaded.orphans = self.orphans;
        loaded
    }
}

#[derive(Default)]
pub(super) struct Loaded {
    pub(super) state: StoreState,
    pub(super) skipped: Vec<String>,
    pub(super) orphans: Vec<String>,
}

pub(super) fn parse_entries(entries: Vec<KvEntry>) -> Loaded {
    let mut raw = RawEntries::default();
    for entry in entries {
        raw.add(entry);
    }
    raw.into_state()
}

fn keep<T: serde::de::DeserializeOwned>(
    map: &mut HashMap<String, T>,
    id: &str,
    value: Value,
    unreadable: &mut HashSet<String>,
) {
    match serde_json::from_value(value) {
        Ok(parsed) => {
            map.insert(id.to_owned(), parsed);
        }
        Err(_) => {
            unreadable.insert(id.to_owned());
        }
    }
}

fn sweep<'a>(
    ids: impl Iterator<Item = &'a String>,
    resident: &HashSet<String>,
    key: fn(&str) -> String,
    orphans: &mut Vec<String>,
) {
    for id in ids.filter(|id| !resident.contains(*id)) {
        orphans.push(key(id));
    }
}

pub(super) fn load_record(
    account: &StoredAccount,
    grant: &StoredGrant,
    state: &StoredState,
    meta: Option<&String>,
) -> AccountRecord {
    AccountRecord {
        id: account.id.clone(),
        vendor: account.vendor,
        label: account.label.clone(),
        identity: account.identity.clone(),
        created_at: account.created_at,
        state: state.state,
        grant: TokenGrant {
            access_token: SecretString::new(grant.access_token.clone()),
            refresh_token: SecretString::new(grant.refresh_token.clone()),
            expires_at: grant.expires_at,
        },
        vendor_meta_json: normal_meta(meta.map_or_else(String::new, Clone::clone)),
        quarantine_reason: state.reason.clone(),
        updated_at: state.updated_at,
    }
}

#[derive(PartialEq, Eq)]
enum Attach {
    Attached,
    Kept,
    Orphan,
}

enum Pending {
    Preferred {
        vendor: Vendor,
        account_id: String,
    },
    Affinity {
        session_id: String,
        vendor: Vendor,
        pinned: StoredAffinity,
    },
}

impl Pending {
    fn parse(key: &str, value: &Value) -> Option<Self> {
        if let Some(raw) = key.strip_prefix("preferred:")
            && let Ok(vendor) = Vendor::parse(raw)
            && let Some(account_id) = value.as_str()
        {
            return Some(Self::Preferred {
                vendor,
                account_id: account_id.to_owned(),
            });
        }
        let rest = key.strip_prefix("affinity:")?;
        let (session_id, raw) = rest.rsplit_once(':')?;
        let vendor = Vendor::parse(raw).ok()?;
        let pinned = StoredAffinity::deserialize(value).ok()?;
        Some(Self::Affinity {
            session_id: session_id.to_owned(),
            vendor,
            pinned,
        })
    }

    fn target(&self) -> &str {
        match self {
            Self::Preferred { account_id, .. } => account_id,
            Self::Affinity { pinned, .. } => &pinned.account_id,
        }
    }
}

pub(super) fn attach_pending(
    state: &mut StoreState,
    key: &str,
    value: &Value,
    known: &HashSet<String>,
    unreadable: &HashSet<String>,
) -> Attach {
    let Some(pending) = Pending::parse(key, value) else {
        return Attach::Orphan;
    };
    if !known.contains(pending.target()) {
        return if unreadable.contains(pending.target()) {
            Attach::Kept
        } else {
            Attach::Orphan
        };
    }
    match pending {
        Pending::Preferred { vendor, account_id } => {
            state.preferred.insert(vendor, account_id);
        }
        Pending::Affinity {
            session_id,
            vendor,
            pinned,
        } => {
            state.affinity.insert((session_id, vendor), pinned);
        }
    }
    Attach::Attached
}

pub(super) fn cascade_keys(state: &StoreState, account_id: &str) -> Vec<String> {
    let affinity = state
        .affinity
        .iter()
        .filter(|(_, pinned)| pinned.account_id == account_id)
        .map(|((session_id, vendor), _)| affinity_key(session_id, *vendor));
    let preferred = state
        .preferred
        .iter()
        .filter(|(_, preferred)| *preferred == account_id)
        .map(|(vendor, _)| preferred_key(*vendor));
    affinity.chain(preferred).collect()
}

pub(super) fn account_key(id: &str) -> String {
    format!("account:{id}")
}

pub(super) fn state_key(id: &str) -> String {
    format!("state:{id}")
}

pub(super) fn grant_key(id: &str) -> String {
    format!("grant:{id}")
}

pub(super) fn meta_key(id: &str) -> String {
    format!("meta:{id}")
}

pub(super) fn preferred_key(vendor: Vendor) -> String {
    format!("preferred:{}", vendor.as_str())
}

pub(super) fn affinity_key(session_id: &str, vendor: Vendor) -> String {
    format!("affinity:{session_id}:{}", vendor.as_str())
}

pub(super) fn normal_meta(raw: String) -> String {
    if raw.trim().is_empty() {
        "{}".to_owned()
    } else {
        raw
    }
}

pub(super) fn to_value<T: Serialize>(value: &T) -> Result<Value, StoreError> {
    serde_json::to_value(value).map_err(|err| StoreError::Encode(err.to_string()))
}

pub(super) fn grant_value(grant: &TokenGrant) -> Value {
    json!({
        "access_token": grant.access_token.expose(),
        "refresh_token": grant.refresh_token.expose(),
        "expires_at": grant.expires_at,
    })
}
