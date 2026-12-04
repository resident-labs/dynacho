use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct KernelStatus {
    #[serde(default)]
    pub plugins: Vec<PluginRow>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PluginRow {
    pub id: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub state: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Catalog {
    #[serde(default)]
    pub plugins: Vec<CatalogPlugin>,
    #[serde(default)]
    pub bundles: Vec<CatalogBundle>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CatalogPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub source_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CatalogBundle {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub plugins: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PluginsViewState {
    #[serde(default)]
    pub tab: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub filter: String,
    #[serde(default)]
    pub category: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum CatalogState {
    #[default]
    NotLoaded,
    Loading,
    Loaded {
        catalog: Catalog,
    },
    Error {
        message: String,
        #[serde(default)]
        cached: Option<Catalog>,
    },
}

impl CatalogState {
    pub(crate) fn cached_catalog(&self) -> Option<&Catalog> {
        match self {
            Self::Loaded { catalog } => Some(catalog),
            Self::Error { cached, .. } => cached.as_ref(),
            Self::NotLoaded | Self::Loading => None,
        }
    }

    pub(crate) fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }
}

pub(crate) fn is_active(row: &PluginRow) -> bool {
    row.state.as_str() == Some("Active")
}

pub(crate) fn is_disabled(row: &PluginRow) -> bool {
    row.state.as_str() == Some("Disabled")
}

pub(crate) fn failed_reason(row: &PluginRow) -> Option<&str> {
    row.state.get("Failed").and_then(Value::as_str)
}

pub(crate) fn pending_missing(row: &PluginRow) -> Option<Vec<String>> {
    row.state
        .get("Pending")
        .and_then(|pending| pending.get("missing"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
}
