use serde::{Deserialize, Serialize};

#[cfg(feature = "native")]
mod native;

#[cfg(feature = "native")]
pub use native::DynaMarketplacePlugin;

pub const SERVICE: &str = "service.dyna_marketplace";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Catalog {
    pub plugins: Vec<CatalogPlugin>,
    #[serde(default)]
    pub bundles: Vec<CatalogBundle>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CatalogPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub summary: String,
    pub category: String,
    pub source_url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CatalogBundle {
    pub id: String,
    pub name: String,
    pub version: String,
    pub summary: String,
    pub category: String,
    #[serde(default)]
    pub source_url: String,
    pub plugins: Vec<String>,
}
