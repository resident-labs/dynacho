use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::ROOMS_SERVICE;
use crate::models::{
    Edit, Profile, ProfileRes, RemovedRes, RoomsList, Route, SessionsList, valid_name,
};
use crate::route;
use crate::store;

pub(crate) async fn apply_edit<H: Host + ?Sized>(host: &H, edit: Edit) -> Result<Value, HostError> {
    match edit {
        Edit::Create { profile } => encode(&create(host, profile).await?),
        Edit::Update { profile } => encode(&update(host, profile).await?),
        Edit::Remove { name } => encode(&remove(host, &name).await?),
    }
}

async fn validate_profile<H: Host + ?Sized>(
    host: &H,
    profile: Profile,
) -> Result<Profile, HostError> {
    let account_providers = if profile.route == Route::Accounts {
        route::list_account_providers(host).await?
    } else {
        Vec::new()
    };
    profile.validated(&account_providers)
}

async fn create<H: Host + ?Sized>(host: &H, profile: Profile) -> Result<ProfileRes, HostError> {
    let profile = validate_profile(host, profile).await?;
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
    let profile = validate_profile(host, profile).await?;
    require(host, &profile.name).await?;
    store::put_profile(host, &profile).await?;
    Ok(ProfileRes { profile })
}

async fn remove<H: Host + ?Sized>(host: &H, name: &str) -> Result<RemovedRes, HostError> {
    let name = valid_name(name)?;
    let open = open_sessions_on(host, &name).await?;
    if !open.is_empty() {
        return Err(HostError::new(
            "profile_in_use",
            format!(
                "profile '{name}' is used by open sessions: {}; move them to another profile with the session tool's set_profile, or close them, first",
                open.join(", ")
            ),
        ));
    }
    let removed = store::get_profile(host, &name).await?.is_some();
    if removed {
        store::delete_profile(host, &name).await?;
    }
    Ok(RemovedRes { removed })
}

async fn open_sessions_on<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> Result<Vec<String>, HostError> {
    let listed: RoomsList = call_json(host, ROOMS_SERVICE, "list_rooms", &json!({})).await?;
    let mut open = Vec::new();
    for room in &listed.rooms {
        let res: SessionsList = call_json(
            host,
            ROOMS_SERVICE,
            "list_sessions",
            &json!({ "room_id": room.id }),
        )
        .await?;
        open.extend(
            res.sessions
                .into_iter()
                .map(|s| s.session)
                .filter(|s| s.profile.trim() == profile && s.state != "closed")
                .map(|s| format!("{}/{}", room.name, s.name)),
        );
    }
    Ok(open)
}

pub(crate) async fn require<H: Host + ?Sized>(host: &H, name: &str) -> Result<Profile, HostError> {
    store::get_profile(host, name).await?.ok_or_else(|| {
        HostError::new(
            "profile_not_found",
            format!("no profile named '{name}'; list them with the profile tool or in Settings > Profiles"),
        )
    })
}
