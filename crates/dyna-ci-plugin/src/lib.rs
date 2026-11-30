#![forbid(unsafe_code)]

mod api;
mod github_http;
mod host;
mod manifest;
mod native;
mod podman;
mod scaleset;
mod store;
#[cfg(test)]
mod tests;

pub use api::{CiPluginConfig, caller_policy};
pub use native::DynaCiNativePlugin;
