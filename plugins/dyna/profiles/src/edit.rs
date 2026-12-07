use dyna_session_contracts::{ListNodesReq, ListNodesRes, METHOD_LIST_NODES, SESSION_TREE};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::{Edit, Profile, ProfileRes, RemovedRes, valid_name};
use crate::route;
use crate::store;

pub(crate) async fn decode_create_profile<H: Host + ?Sized>(
    host: &H,
    raw: Value,
) -> Result<Profile, HostError> {
    let codemode_omitted = raw.get("codemode_only").is_none_or(Value::is_null);
    let mut profile: Profile = decode(raw)?;
    if codemode_omitted {
        profile.codemode_only = route::default_codemode_only(host, &profile.provider).await?;
    }
    Ok(profile)
}

pub(crate) async fn apply_edit<H: Host + ?Sized>(host: &H, edit: Edit) -> Result<Value, HostError> {
    match edit {
        Edit::Create { profile } => encode(&create(host, profile).await?),
        Edit::Update { profile } => encode(&update(host, profile, true).await?),
        Edit::Remove { name } => encode(&remove(host, &name).await?),
    }
}

pub(crate) async fn update_without_codemode<H: Host + ?Sized>(
    host: &H,
    profile: Profile,
) -> Result<Value, HostError> {
    encode(&update(host, profile, false).await?)
}

async fn validate_profile<H: Host + ?Sized>(
    host: &H,
    profile: Profile,
) -> Result<Profile, HostError> {
    let account_providers = route::list_account_providers(host).await?;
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
    store::put_codemode_only(host, &profile.name, profile.codemode_only).await?;
    store::put_profile_record(host, &profile).await?;
    notify_changed(host, &profile.name).await;
    Ok(ProfileRes { profile })
}

async fn update<H: Host + ?Sized>(
    host: &H,
    profile: Profile,
    write_codemode: bool,
) -> Result<ProfileRes, HostError> {
    let profile = validate_profile(host, profile).await?;
    require(host, &profile.name).await?;
    if write_codemode {
        store::put_codemode_only(host, &profile.name, profile.codemode_only).await?;
    }
    store::put_profile_record(host, &profile).await?;
    notify_changed(host, &profile.name).await;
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
        notify_changed(host, &name).await;
    }
    Ok(RemovedRes { removed })
}

async fn notify_changed<H: Host + ?Sized>(host: &H, name: &str) {
    let topic = crate::manifest::TOPIC_PROFILES_CHANGED;
    let payload = serde_json::json!({ "name": name });
    let _ = host.publish(topic, payload).await;
}

async fn open_sessions_on<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> Result<Vec<String>, HostError> {
    let listed: ListNodesRes = match call_json(
        host,
        SESSION_TREE,
        METHOD_LIST_NODES,
        &ListNodesReq::default(),
    )
    .await
    {
        Ok(res) => res,
        Err(err) if err.code == "service_not_found" => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    Ok(listed
        .nodes
        .into_iter()
        .filter(|node| node.profile.as_deref().map(str::trim) == Some(profile))
        .map(|node| {
            let scope = node.scope_name.as_deref().unwrap_or(&node.scope_id);
            let name = node.name.as_deref().unwrap_or(&node.session_id);
            format!("{scope}/{name}")
        })
        .collect())
}

pub(crate) async fn require<H: Host + ?Sized>(host: &H, name: &str) -> Result<Profile, HostError> {
    store::get_profile(host, name).await?.ok_or_else(|| {
        HostError::new(
            "profile_not_found",
            format!("no profile named '{name}'; list them with the profile tool or in Settings > Profiles"),
        )
    })
}
