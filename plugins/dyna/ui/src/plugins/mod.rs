mod browse;
mod bundles;
mod installed;
pub(crate) mod model;

use std::collections::BTreeMap;

use dyna_ui_nodes::{self as nodes, Action};
use nacho_contracts::runtime::{ListRuntimesRes, RuntimeTarget};
use nacho_contracts::services;
use nacho_contracts::topics;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, ScrollMode, SurfaceBg, TextSize,
    UiActionRes, UiNode, UiSurface, UiTone, WindowRegion,
};
use serde_json::{Value, json};

use crate::api::invalid_action;
use crate::host::{Host, HostError, decode};
use crate::manifest::{ID, MARKETPLACE_SERVICE, SERVICE};
use crate::shell::{self, PLUGINS_PROVIDER_ID};
use crate::store;

use self::model::{Catalog, CatalogState, KernelStatus, PluginsViewState, is_active};

pub(crate) const ACTION_SET_TAB: &str = "ui.plugins.set_tab";
pub(crate) const ACTION_SET_SEARCH: &str = "ui.plugins.set_search";
pub(crate) const ACTION_SET_FILTER: &str = "ui.plugins.set_filter";
pub(crate) const ACTION_SET_CATEGORY: &str = "ui.plugins.set_category";
pub(crate) const ACTION_REFRESH: &str = "ui.plugins.refresh";

const VIEW_STATE_KEY: &str = "plugins_view";
const CATALOG_STATE_KEY: &str = "plugins_catalog";

pub(crate) async fn handle<H: Host + ?Sized>(
    host: &H,
    action_id: &str,
    payload: &Value,
) -> Option<Result<UiActionRes, HostError>> {
    match action_id {
        ACTION_SET_TAB => Some(set_tab(host, payload).await),
        ACTION_SET_SEARCH => Some(set_search(host, payload).await),
        ACTION_SET_FILTER => Some(set_filter(host, payload).await),
        ACTION_SET_CATEGORY => Some(set_category(host, payload).await),
        ACTION_REFRESH => Some(refresh_catalog(host).await),
        _ => None,
    }
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let status = load_kernel_status(host).await;
    let view = load_view_state(host).await;
    let catalog = load_catalog_state(host).await;
    let runtimes = load_runtimes(host).await;
    let (active_count, total) = status.as_ref().map_or((0, 0), |s| {
        let active = s.plugins.iter().filter(|row| is_active(row)).count();
        (active, s.plugins.len())
    });
    let installed_map = installed_versions(status.as_ref().ok());
    let mut children = vec![tabs_bar(
        &view,
        status.as_ref().ok().map(|s| s.plugins.len()),
        &catalog,
    )];
    match active_tab(&view) {
        "browse" => children.extend(browse::section(&view, &catalog, &installed_map)),
        _ => children.extend(installed::section(
            status.as_ref().map_err(String::as_str),
            &view,
            &runtimes,
        )),
    }
    let scroll = UiNode::Scroll {
        id: "plugins-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            padding_x: Some(32),
            padding_y: Some(24),
            animation: Some(nodes::fade_in()),
            ..NodeStyle::default()
        },
        mode: ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: vec![nodes::centered(860, 18, children)],
    };
    let root = nodes::stage(vec![top_bar(status.is_ok(), active_count, total), scroll]);
    Ok(shell::surface(PLUGINS_PROVIDER_ID, root))
}

async fn load_kernel_status<H: Host + ?Sized>(host: &H) -> Result<KernelStatus, String> {
    let value = host
        .call(services::KERNEL_CONTROL, "status", Value::Null)
        .await
        .map_err(|err| format!("{}: {}", err.code, err.message))?;
    decode(value).map_err(|err| err.message)
}

async fn load_runtimes<H: Host + ?Sized>(host: &H) -> BTreeMap<String, RuntimeTarget> {
    host.call(services::RUNTIMES, "list", Value::Null)
        .await
        .ok()
        .and_then(|value| serde_json::from_value::<ListRuntimesRes>(value).ok())
        .map(|listed| {
            listed
                .runtimes
                .into_iter()
                .filter(|target| !target.plugin_id.is_empty())
                .map(|target| (target.plugin_id.clone(), target))
                .collect()
        })
        .unwrap_or_default()
}

fn installed_versions(status: Option<&KernelStatus>) -> BTreeMap<String, String> {
    status
        .map(|s| {
            s.plugins
                .iter()
                .map(|row| (row.id.clone(), row.version.clone()))
                .collect()
        })
        .unwrap_or_default()
}

async fn load_view_state<H: Host + ?Sized>(host: &H) -> PluginsViewState {
    store::get(host, VIEW_STATE_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

async fn load_catalog_state<H: Host + ?Sized>(host: &H) -> CatalogState {
    store::get(host, CATALOG_STATE_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn active_tab(view: &PluginsViewState) -> &str {
    if view.tab == "browse" {
        "browse"
    } else {
        "installed"
    }
}

fn top_bar(status_ok: bool, active: usize, total: usize) -> UiNode {
    let mut left_items = vec![nodes::bold("Plugins", TextSize::Sm, UiTone::Default)];
    if status_ok {
        let badge_tone = if active == total && total > 0 {
            UiTone::Success
        } else if total > 0 {
            UiTone::Warning
        } else {
            UiTone::Muted
        };
        left_items.push(nodes::badge(format!("{active} / {total} active"), badge_tone));
    } else {
        left_items.push(nodes::badge("Status unavailable", UiTone::Danger));
    }
    let back = Action::new(ID, "plugins-back", "service.ui.shell", "back")
        .icon("x")
        .tooltip("Back")
        .variant(ButtonVariant::Icon)
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(46),
            padding_x: Some(18),
            border: Some(BorderSide::Bottom),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            window_region: WindowRegion::Drag,
            ..NodeStyle::default()
        },
        vec![nodes::row(8, left_items), back],
    )
}

fn tabs_bar(
    view: &PluginsViewState,
    installed_count: Option<usize>,
    catalog: &CatalogState,
) -> UiNode {
    let tab = active_tab(view);
    let installed_label = installed_count.map_or_else(
        || "Installed".to_owned(),
        |count| format!("Installed ({count})"),
    );
    let browse_label = catalog.cached_catalog().map_or_else(
        || "Browse".to_owned(),
        |cat| format!("Browse ({})", cat.plugins.len()),
    );
    let left = nodes::row(
        6,
        vec![
            tab_button("installed", &installed_label, "puzzle", tab),
            tab_button("browse", &browse_label, "package", tab),
        ],
    );
    let refresh_label = if catalog.is_loading() {
        "Refreshing..."
    } else {
        "Refresh"
    };
    let refresh = Action::new(ID, "marketplace-refresh", SERVICE, ACTION_REFRESH)
        .icon("refresh-cw")
        .label(refresh_label)
        .tooltip("Fetch official signed catalog")
        .variant(ButtonVariant::Secondary)
        .disabled(catalog.is_loading())
        .build();
    nodes::justify_row(10, Justify::Between, vec![left, refresh])
}

fn tab_button(id: &str, label: &str, icon: &str, current: &str) -> UiNode {
    Action::new(ID, &format!("plugins-tab-{id}"), SERVICE, ACTION_SET_TAB)
        .icon(icon)
        .label(label)
        .variant(if current == id {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Ghost
        })
        .payload(json!({ "tab": id }))
        .build()
}

async fn set_tab<H: Host + ?Sized>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let tab = match payload.get("tab").and_then(Value::as_str) {
        Some("browse") => "browse",
        _ => "installed",
    };
    let mut view = load_view_state(host).await;
    view.tab = tab.to_owned();
    store::put(host, VIEW_STATE_KEY, &view).await?;
    emit_plugins_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: json!({ "tab": tab }),
    })
}

async fn set_search<H: Host + ?Sized>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let query = payload_search(payload);
    let mut view = load_view_state(host).await;
    view.query = query.clone();
    store::put(host, VIEW_STATE_KEY, &view).await?;
    emit_plugins_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: json!({ "query": query }),
    })
}

fn payload_search(payload: &Value) -> String {
    payload
        .get("fields")
        .and_then(|fields| fields.get("plugins_search"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("query").and_then(Value::as_str))
        .or_else(|| payload.get("value").and_then(Value::as_str))
        .or_else(|| payload.get("text").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

async fn set_filter<H: Host + ?Sized>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Some(raw) = payload.get("filter").and_then(Value::as_str) else {
        return Ok(invalid_action("filter is required"));
    };
    let normalized = match raw {
        "active" => "active",
        "inactive" => "inactive",
        _ => "all",
    };
    let mut view = load_view_state(host).await;
    view.filter = normalized.to_owned();
    store::put(host, VIEW_STATE_KEY, &view).await?;
    emit_plugins_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: json!({ "filter": normalized }),
    })
}

async fn set_category<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let category = payload
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .to_owned();
    let mut view = load_view_state(host).await;
    view.category = category.clone();
    store::put(host, VIEW_STATE_KEY, &view).await?;
    emit_plugins_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: json!({ "category": category }),
    })
}

async fn refresh_catalog<H: Host + ?Sized>(host: &H) -> Result<UiActionRes, HostError> {
    let previous = load_catalog_state(host).await.cached_catalog().cloned();
    store::put(host, CATALOG_STATE_KEY, &CatalogState::Loading).await?;
    emit_plugins_updated(host).await;
    let fetched = host
        .call(MARKETPLACE_SERVICE, "refresh", json!({}))
        .await
        .and_then(decode::<Catalog>);
    match fetched {
        Ok(catalog) => {
            let count = catalog.plugins.len();
            let bundles = catalog.bundles.len();
            store::put(host, CATALOG_STATE_KEY, &CatalogState::Loaded { catalog }).await?;
            emit_plugins_updated(host).await;
            Ok(UiActionRes {
                ok: true,
                message: None,
                data: json!({ "plugins": count, "bundles": bundles }),
            })
        }
        Err(err) => {
            let message = format!("{}: {}", err.code, err.message);
            store::put(
                host,
                CATALOG_STATE_KEY,
                &CatalogState::Error {
                    message: message.clone(),
                    cached: previous,
                },
            )
            .await?;
            emit_plugins_updated(host).await;
            Ok(UiActionRes {
                ok: false,
                message: Some(message),
                data: Value::Null,
            })
        }
    }
}

async fn emit_plugins_updated<H: Host + ?Sized>(host: &H) {
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "plugins", "plugin_id": ID }),
        )
        .await;
}

pub(super) fn group_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Vertical,
        radius: Some(12),
        bg: Some(SurfaceBg::Card),
        border: Some(BorderSide::All),
        ..NodeStyle::default()
    }
}

pub(super) fn row_style(padding_x: u16, padding_y: u16) -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Center),
        gap: Some(12),
        padding_x: Some(padding_x),
        padding_y: Some(padding_y),
        ..NodeStyle::default()
    }
}
