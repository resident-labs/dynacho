use serde_json::Value;

use crate::host::{Host, HostError, encode};
use crate::models::{
    Edit, HostDefaultRes, Profile, ProfileRes, RemovedRes, RoomDefaultRes, valid_name,
};
use crate::store;

pub(crate) async fn apply_edit<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    edit: Edit,
) -> Result<Value, HostError> {
    match edit {
        Edit::Create { profile } => encode(&create(host, profile).await?),
        Edit::Update { profile } => encode(&update(host, profile).await?),
        Edit::Remove { name } => encode(&remove(host, &name).await?),
        Edit::SetRoomDefault { profile } => {
            encode(&set_room_default(host, room_id, profile.as_deref()).await?)
        }
        Edit::SetHostDefault { profile } => {
            encode(&set_host_default(host, profile.as_deref()).await?)
        }
    }
}

async fn create<H: Host + ?Sized>(host: &H, profile: Profile) -> Result<ProfileRes, HostError> {
    let profile = profile.validated()?;
    if store::get_profile(host, &profile.name).await?.is_some() {
        return Err(HostError::new(
            "profile_exists",
            format!(
                "profile '{}' already exists; update it instead",
                profile.name
            ),
        ));
    }
    store::put_profile(host, &profile).await?;
    Ok(ProfileRes { profile })
}

async fn update<H: Host + ?Sized>(host: &H, profile: Profile) -> Result<ProfileRes, HostError> {
    let profile = profile.validated()?;
    require(host, &profile.name).await?;
    store::put_profile(host, &profile).await?;
    Ok(ProfileRes { profile })
}

async fn remove<H: Host + ?Sized>(host: &H, name: &str) -> Result<RemovedRes, HostError> {
    let name = valid_name(name)?;
    let mut defaults: Vec<String> = store::rooms_defaulting_to(host, &name)
        .await?
        .into_iter()
        .map(|room_id| format!("room {room_id}"))
        .collect();
    if store::get_host_default(host).await?.as_deref() == Some(name.as_str()) {
        defaults.insert(0, "the host".to_owned());
    }
    if !defaults.is_empty() {
        return Err(HostError::new(
            "profile_in_use",
            format!(
                "profile '{name}' is the default of {}; make another profile the default there, or clear it, first",
                defaults.join(", ")
            ),
        ));
    }
    let removed = store::get_profile(host, &name).await?.is_some();
    if removed {
        store::delete_profile(host, &name).await?;
    }
    Ok(RemovedRes { removed })
}

pub(crate) async fn set_room_default<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    profile: Option<&str>,
) -> Result<RoomDefaultRes, HostError> {
    let room_id = room_id.trim();
    if room_id.is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "a room default needs a room_id",
        ));
    }
    let chosen = profile.map(str::trim).filter(|name| !name.is_empty());
    match chosen {
        Some(name) => {
            let found = require(host, name).await?;
            store::put_room_default(host, room_id, &found.name).await?;
        }
        None => store::delete_room_default(host, room_id).await?,
    }
    Ok(RoomDefaultRes {
        room_id: room_id.to_owned(),
        profile: chosen.map(str::to_owned),
    })
}

pub(crate) async fn set_host_default<H: Host + ?Sized>(
    host: &H,
    profile: Option<&str>,
) -> Result<HostDefaultRes, HostError> {
    let chosen = profile.map(str::trim).filter(|name| !name.is_empty());
    match chosen {
        Some(name) => {
            let found = require(host, name).await?;
            store::put_host_default(host, &found.name).await?;
        }
        None => store::delete_host_default(host).await?,
    }
    Ok(HostDefaultRes {
        profile: chosen.map(str::to_owned),
    })
}

pub(crate) async fn require<H: Host + ?Sized>(host: &H, name: &str) -> Result<Profile, HostError> {
    store::get_profile(host, name).await?.ok_or_else(|| {
        HostError::new(
            "profile_not_found",
            format!("no profile named '{name}'; list them with the profile tool or in Settings > Profiles"),
        )
    })
}
