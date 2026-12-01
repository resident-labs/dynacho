use std::collections::{HashMap, HashSet};

use dyna_accounts_contracts::AccountState;
use nacho_contracts::storage::KvEntry;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AccountRecord, StoreError, StoreState, StoredLimit};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StoredAccount {
    pub(super) id: String,
    pub(super) provider_id: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredAffinity {
    pub(super) account_id: String,
    pub(super) pinned_at: i64,
}

#[derive(Default)]
struct RawEntries {
    accounts: HashMap<String, StoredAccount>,
    states: HashMap<String, StoredState>,
    limits: HashMap<String, StoredLimit>,
    pending: Vec<(String, Value)>,
    migrated_model_pool: bool,
    migrated_acp_agent: bool,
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
            "state" => keep(&mut self.states, &rest, value, &mut self.unreadable),
            "limit" => keep(&mut self.limits, &rest, value, &mut self.unreadable),
            "meta" if rest == "migrated_model_pool" => {
                self.migrated_model_pool = value.as_bool().unwrap_or(true);
            }
            "meta" if rest == "migrated_acp_agent" => {
                self.migrated_acp_agent = value.as_bool().unwrap_or(true);
            }
            "preferred" | "affinity" => self.pending.push((format!("{kind}:{rest}"), value)),
            _ => self.orphans.push(format!("{kind}:{rest}")),
        }
    }

    fn into_state(mut self) -> Loaded {
        let mut loaded = Loaded {
            state: StoreState {
                migrated_model_pool: self.migrated_model_pool,
                migrated_acp_agent: self.migrated_acp_agent,
                ..StoreState::default()
            },
            ..Loaded::default()
        };
        let mut known = HashSet::new();
        for (id, account) in &self.accounts {
            if self.unreadable.contains(id) {
                continue;
            }
            if let Some(account_state) = self.states.get(id) {
                let record = load_record(account, account_state);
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
        sweep(self.states.keys(), &resident, state_key, &mut self.orphans);
        for (id, limit) in self.limits {
            if known.contains(&id) {
                loaded.state.limits.insert(id, limit);
            } else if !self.unreadable.contains(&id) {
                self.orphans.push(limit_key(&id));
            }
        }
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

fn load_record(account: &StoredAccount, state: &StoredState) -> AccountRecord {
    AccountRecord {
        id: account.id.clone(),
        provider_id: account.provider_id.clone(),
        label: account.label.clone(),
        identity: account.identity.clone(),
        created_at: account.created_at,
        state: state.state,
        reason: state.reason.clone(),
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
        provider_id: String,
        account_id: String,
    },
    Affinity {
        session_id: String,
        provider_id: String,
        pinned: StoredAffinity,
    },
}

impl Pending {
    fn parse(key: &str, value: &Value) -> Option<Self> {
        if let Some(provider_id) = key.strip_prefix("preferred:")
            && !provider_id.is_empty()
            && let Some(account_id) = value.as_str()
        {
            return Some(Self::Preferred {
                provider_id: provider_id.to_owned(),
                account_id: account_id.to_owned(),
            });
        }
        let rest = key.strip_prefix("affinity:")?;
        let (session_id, provider_id) = rest.rsplit_once(':')?;
        if session_id.is_empty() || provider_id.is_empty() {
            return None;
        }
        let pinned = StoredAffinity::deserialize(value).ok()?;
        Some(Self::Affinity {
            session_id: session_id.to_owned(),
            provider_id: provider_id.to_owned(),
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

fn attach_pending(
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
        Pending::Preferred {
            provider_id,
            account_id,
        } => {
            state.preferred.insert(provider_id, account_id);
        }
        Pending::Affinity {
            session_id,
            provider_id,
            pinned,
        } => {
            state.affinity.insert((session_id, provider_id), pinned);
        }
    }
    Attach::Attached
}

pub(super) fn cascade_keys(state: &StoreState, account_id: &str) -> Vec<String> {
    let affinity = state
        .affinity
        .iter()
        .filter(|(_, pinned)| pinned.account_id == account_id)
        .map(|((session_id, provider_id), _)| affinity_key(session_id, provider_id));
    let preferred = state
        .preferred
        .iter()
        .filter(|(_, preferred)| *preferred == account_id)
        .map(|(provider_id, _)| preferred_key(provider_id));
    affinity.chain(preferred).collect()
}

pub(super) fn account_key(id: &str) -> String {
    format!("account:{id}")
}

pub(super) fn state_key(id: &str) -> String {
    format!("state:{id}")
}

pub(super) fn limit_key(id: &str) -> String {
    format!("limit:{id}")
}

pub(super) fn preferred_key(provider_id: &str) -> String {
    format!("preferred:{provider_id}")
}

pub(super) fn affinity_key(session_id: &str, provider_id: &str) -> String {
    format!("affinity:{session_id}:{provider_id}")
}

pub(super) fn to_value<T: Serialize>(value: &T) -> Result<Value, StoreError> {
    serde_json::to_value(value).map_err(|err| StoreError::Encode(err.to_string()))
}
