use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::UiSelection;
use crate::shell::UI_SHELL;

pub(crate) const NS_UI: &str = "dyna_ui_state";
pub(crate) const SELECTION_KEY: &str = "selection";
pub(crate) const DEPTH_FILTER_KEY: &str = "feed_depth_filter";
pub(crate) const SETTINGS_TAB_KEY: &str = "settings_tab";
pub(crate) const SETTINGS_ROOM_KEY: &str = "settings_room";
pub(crate) const NOTICE_KEY: &str = "notice";

pub(crate) async fn get_selection<H: Host + ?Sized>(host: &H) -> Result<UiSelection, HostError> {
    let req = KvGetReq {
        namespace: NS_UI.to_owned(),
        key: SELECTION_KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let mut selection = match res.value {
        Some(raw) => decode(raw)?,
        None => UiSelection::default(),
    };
    let req = KvGetReq {
        namespace: NS_UI.to_owned(),
        key: DEPTH_FILTER_KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    if let Some(raw) = res.value {
        selection.feed_depth_filter = decode(raw)?;
    }
    Ok(selection)
}

pub(crate) async fn update_selection<H, F>(host: &H, update: F) -> Result<UiSelection, HostError>
where
    H: Host + ?Sized,
    F: FnOnce(&mut UiSelection),
{
    let mut current = get_selection(host).await?;
    update(&mut current);
    put(host, SELECTION_KEY, &current).await?;
    Ok(current)
}

pub(crate) async fn set_depth_filter<H: Host + ?Sized>(
    host: &H,
    depth: &str,
) -> Result<UiSelection, HostError> {
    put(host, DEPTH_FILTER_KEY, &depth).await?;
    get_selection(host).await
}

pub(crate) async fn settings_tab<H: Host + ?Sized>(host: &H) -> Result<String, HostError> {
    get_text(host, SETTINGS_TAB_KEY).await
}

pub(crate) async fn set_settings_tab<H: Host + ?Sized>(host: &H, tab: &str) -> Result<(), HostError> {
    put(host, SETTINGS_TAB_KEY, tab).await
}

pub(crate) async fn settings_room<H: Host + ?Sized>(host: &H) -> Result<String, HostError> {
    get_text(host, SETTINGS_ROOM_KEY).await
}

pub(crate) async fn set_settings_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<(), HostError> {
    put(host, SETTINGS_ROOM_KEY, room_id).await
}

pub(crate) async fn notice<H: Host + ?Sized>(host: &H) -> Result<String, HostError> {
    get_text(host, NOTICE_KEY).await
}

pub(crate) async fn set_notice<H: Host + ?Sized>(host: &H, text: &str) -> Result<(), HostError> {
    put(host, NOTICE_KEY, text).await
}

async fn get_text<H: Host + ?Sized>(host: &H, key: &str) -> Result<String, HostError> {
    Ok(get(host, key).await?.unwrap_or_default())
}

pub(crate) async fn get<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    key: &str,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: NS_UI.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value.map(decode).transpose()
}

pub(crate) async fn put<H: Host + ?Sized, T: serde::Serialize + ?Sized>(
    host: &H,
    key: &str,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NS_UI.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

fn sidebar_open_default() -> bool {
    true
}

#[derive(Deserialize)]
pub(crate) struct StudioView {
    #[serde(default = "sidebar_open_default")]
    pub sidebar_open: bool,
    #[serde(default)]
    pub active_view: String,
    #[serde(default)]
    pub theme_mode: String,
    #[serde(default)]
    pub use_system_titlebar: bool,
}

pub(crate) async fn studio_view<H: Host + ?Sized>(host: &H) -> Result<StudioView, HostError> {
    decode(host.call(UI_SHELL, "get_state", Value::Null).await?)
}
