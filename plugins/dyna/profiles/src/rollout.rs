use dyna_accounts_contracts::AccountProvider;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError};
use crate::models::Profile;
use crate::route;
use crate::store;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProfileRolloutStatus {
    Switched,
    AlreadyOn,
    Unsupported,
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
    let profiles = store::list_profiles(host).await?;
    let providers = route::list_account_providers(host).await?;
    let mut entries = Vec::with_capacity(profiles.len());
    for profile in profiles {
        entries.push(rollout_one(host, profile, &providers).await?);
    }
    Ok(RolloutReport { profiles: entries })
}

async fn rollout_one<H: Host + ?Sized>(
    host: &H,
    profile: Profile,
    providers: &[AccountProvider],
) -> Result<ProfileRolloutEntry, HostError> {
    let Some(provider) = providers.iter().find(|p| p.id == profile.provider) else {
        let reason = format!("Provider '{}' is not registered.", profile.provider);
        return Ok(ProfileRolloutEntry {
            name: profile.name,
            provider: profile.provider,
            status: ProfileRolloutStatus::Unsupported,
            reason: Some(reason),
        });
    };
    if !route::supports_codemode_only(provider) {
        let reason = format!(
            "Provider '{}' does not support codemode-only mode.",
            profile.provider
        );
        return Ok(ProfileRolloutEntry {
            name: profile.name,
            provider: profile.provider,
            status: ProfileRolloutStatus::Unsupported,
            reason: Some(reason),
        });
    }
    if profile.codemode_only {
        return Ok(ProfileRolloutEntry {
            name: profile.name,
            provider: profile.provider,
            status: ProfileRolloutStatus::AlreadyOn,
            reason: None,
        });
    }
    let updated = Profile {
        codemode_only: true,
        ..profile.clone()
    };
    store::put_profile(host, &updated).await?;
    let verified = store::get_profile(host, &profile.name).await?;
    if !verified.is_some_and(|saved| saved.codemode_only) {
        return Err(HostError::new(
            "rollout_verify_failed",
            format!(
                "codemode_only rollout write for profile '{}' failed read-back verification",
                profile.name
            ),
        ));
    }
    Ok(ProfileRolloutEntry {
        name: profile.name,
        provider: profile.provider,
        status: ProfileRolloutStatus::Switched,
        reason: None,
    })
}
