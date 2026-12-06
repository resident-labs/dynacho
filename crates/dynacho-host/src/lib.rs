#![forbid(unsafe_code)]

pub mod boot;
mod compute_adapters;
pub mod config;
mod connect_browser;
pub mod connect_http;
mod connect_page;
mod connect_ws;
pub mod git_http;
pub mod http;
pub mod owner_bridge;
mod wasm_plugins;

#[cfg(test)]
mod tests;

pub use boot::{BootError, DynachoHost};
pub use config::{
    AgentCliHostConfig, ConfigError, DEFAULT_HOST, DEFAULT_PORT, HostFileConfig, HostSection,
    ModelPoolHostConfig, PluginsConfig, ResolvedConfig, RoomsHostConfig,
    RoomsMountPayload, ServeArgs, TOKEN_ENV_VAR, validate_bind_security,
};
pub use connect_http::ConnectAuthorizer;
pub use git_http::{build_git_router, build_git_router_with_upstream};
pub use http::{ServeError, build_connect_router, build_router, serve, serve_with_shutdown};
pub use owner_bridge::{OWNER_PLUGIN_ID, OWNER_PLUGIN_VERSION, OwnerBridgePlugin};
