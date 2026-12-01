use std::collections::HashSet;

use nacho_contracts::storage::KvEntry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{SecretString, StoreState, TokenGrant};

#[derive(Debug, Serialize, Deserialize)]
struct StoredGrant {
    access_token: String,
    refresh_token: String,
    expires_at: i64,
}

#[derive(Default)]
pub(super) struct Loaded {
    pub(super) state: StoreState,
    pub(super) skipped: Vec<String>,
}

pub(super) fn parse_entries(entries: Vec<KvEntry>) -> Loaded {
    let mut state = StoreState::default();
    let mut unreadable = HashSet::new();
    for entry in entries {
        let Some((kind, rest)) = entry.key.split_once(':') else {
            continue;
        };
        match kind {
            "grant" => match serde_json::from_value::<StoredGrant>(entry.value) {
                Ok(g) => {
                    state.grants.insert(
                        rest.to_owned(),
                        TokenGrant {
                            access_token: SecretString::new(g.access_token),
                            refresh_token: SecretString::new(g.refresh_token),
                            expires_at: g.expires_at,
                        },
                    );
                }
                Err(_) => {
                    unreadable.insert(rest.to_owned());
                }
            },
            "meta" if rest == "imported" => state.imported = true,
            "meta" => match entry.value.as_str() {
                Some(meta) => {
                    state.metas.insert(rest.to_owned(), normal_meta(meta.to_owned()));
                }
                None => {
                    unreadable.insert(rest.to_owned());
                }
            },
            _ => {}
        }
    }
    let mut skipped: Vec<String> = unreadable.into_iter().collect();
    skipped.sort();
    Loaded { state, skipped }
}

pub(super) fn grant_key(id: &str) -> String {
    format!("grant:{id}")
}

pub(super) fn meta_key(id: &str) -> String {
    format!("meta:{id}")
}

pub(super) fn normal_meta(raw: String) -> String {
    if raw.trim().is_empty() {
        "{}".to_owned()
    } else {
        raw
    }
}

pub(super) fn grant_value(grant: &TokenGrant) -> Value {
    json!({
        "access_token": grant.access_token.expose(),
        "refresh_token": grant.refresh_token.expose(),
        "expires_at": grant.expires_at,
    })
}
