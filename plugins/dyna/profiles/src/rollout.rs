use std::collections::HashMap;

use dyna_accounts_contracts::AccountProvider;
use nacho_contracts::storage::KvEntry;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, decode};
use crate::models::Profile;
use crate::route;
use crate::store;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProfileRolloutStatus {
    Switched,
    AlreadyOn,
    Unsupported,
    Malformed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileRolloutEntry {
    pub name: String,
    pub provider: String,
    pub status: ProfileRolloutStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RolloutReport {
    pub profiles: Vec<ProfileRolloutEntry>,
}

pub(crate) async fn run<H: Host + ?Sized>(host: &H) -> Result<RolloutReport, HostError> {
    let providers = route::list_account_providers(host).await?;
    let raw_entries = store::list_profile_entries(host).await?;
    let flags = store::list_codemode_flags(host).await?;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        if let Some(entry) = rollout_entry(host, raw, &flags, &providers).await? {
            entries.push(entry);
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(RolloutReport { profiles: entries })
}

async fn rollout_entry<H: Host + ?Sized>(
    host: &H,
    raw: KvEntry,
    flags: &HashMap<String, bool>,
    providers: &[AccountProvider],
) -> Result<Option<ProfileRolloutEntry>, HostError> {
    let profile: Profile = match decode(raw.value) {
        Ok(profile) => profile,
        Err(err) => {
            let name = raw
                .key
                .strip_prefix(store::PROFILE_PREFIX)
                .unwrap_or(&raw.key)
                .to_owned();
            return Ok(Some(ProfileRolloutEntry {
                name,
                provider: String::new(),
                status: ProfileRolloutStatus::Malformed,
                reason: Some(format!(
                    "Malformed profile record '{}': {}",
                    raw.key, err.message
                )),
            }));
        }
    };
    let effective = flags
        .get(&profile.name)
        .copied()
        .unwrap_or(profile.codemode_only);
    rollout_valid(host, profile, effective, providers).await
}

async fn rollout_valid<H: Host + ?Sized>(
    host: &H,
    profile: Profile,
    effective: bool,
    providers: &[AccountProvider],
) -> Result<Option<ProfileRolloutEntry>, HostError> {
    let Some(provider) = providers.iter().find(|p| p.id == profile.provider) else {
        let reason = format!("Provider '{}' is not registered.", profile.provider);
        return Ok(Some(ProfileRolloutEntry {
            name: profile.name,
            provider: profile.provider,
            status: ProfileRolloutStatus::Unsupported,
            reason: Some(reason),
        }));
    };
    if !route::supports_codemode_only(provider) {
        let reason = format!(
            "Provider '{}' does not support codemode-only mode.",
            profile.provider
        );
        return Ok(Some(ProfileRolloutEntry {
            name: profile.name,
            provider: profile.provider,
            status: ProfileRolloutStatus::Unsupported,
            reason: Some(reason),
        }));
    }
    if effective {
        return Ok(Some(ProfileRolloutEntry {
            name: profile.name,
            provider: profile.provider,
            status: ProfileRolloutStatus::AlreadyOn,
            reason: None,
        }));
    }
    if !store::has_profile_record(host, &profile.name).await? {
        return Ok(None);
    }
    store::put_codemode_only(host, &profile.name, true).await?;
    if store::get_codemode_only(host, &profile.name).await? != Some(true) {
        return Err(HostError::new(
            "rollout_verify_failed",
            format!(
                "codemode_only rollout write for profile '{}' failed read-back verification",
                profile.name
            ),
        ));
    }
    Ok(Some(ProfileRolloutEntry {
        name: profile.name,
        provider: profile.provider,
        status: ProfileRolloutStatus::Switched,
        reason: None,
    }))
}
