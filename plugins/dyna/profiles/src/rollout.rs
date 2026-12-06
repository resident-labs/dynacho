use dyna_accounts_contracts::AccountProvider;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        if let Some(entry) = rollout_key(host, &raw.key, &providers).await? {
            entries.push(entry);
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(RolloutReport { profiles: entries })
}

fn malformed(name: String, provider: String, reason: String) -> ProfileRolloutEntry {
    ProfileRolloutEntry {
        name,
        provider,
        status: ProfileRolloutStatus::Malformed,
        reason: Some(reason),
    }
}

async fn rollout_key<H: Host + ?Sized>(
    host: &H,
    key: &str,
    providers: &[AccountProvider],
) -> Result<Option<ProfileRolloutEntry>, HostError> {
    let alias = key.strip_prefix(store::PROFILE_PREFIX).unwrap_or(key);
    let Some(raw_profile) = store::get_raw_profile(host, key).await? else {
        return Ok(None);
    };
    let profile: Profile = match decode(raw_profile) {
        Ok(profile) => profile,
        Err(err) => {
            return Ok(Some(malformed(
                alias.to_owned(),
                String::new(),
                format!("Malformed profile record '{key}': {}", err.message),
            )));
        }
    };
    if profile.name != alias {
        return Ok(Some(malformed(
            alias.to_owned(),
            profile.provider,
            format!(
                "Profile record '{key}' has mismatched name '{}'.",
                profile.name
            ),
        )));
    }
    let effective = match store::get_raw_codemode(host, alias).await? {
        None => profile.codemode_only,
        Some(Value::Bool(flag)) => flag,
        Some(_) => {
            return Ok(Some(malformed(
                profile.name,
                profile.provider,
                format!("Malformed codemode flag 'profile_codemode:{alias}': expected boolean."),
            )));
        }
    };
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
