#![forbid(unsafe_code)]

#[cfg(any(feature = "native", test))]
pub mod api;
#[cfg(any(feature = "native", test))]
mod api_unit;
#[cfg(any(feature = "native", test))]
mod gate;
#[cfg(any(feature = "native", test))]
mod gate_read;
#[cfg(any(feature = "native", test))]
mod git_auth;
#[cfg(any(feature = "native", test))]
mod host;
#[cfg(any(feature = "native", test))]
mod integrations;
#[cfg(any(feature = "native", test))]
pub mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(feature = "native", test))]
mod open_gate;
#[cfg(any(feature = "native", test))]
mod ops;
#[cfg(any(feature = "native", test))]
mod ops_api;
#[cfg(any(feature = "native", test))]
mod ops_open;
#[cfg(any(feature = "native", test))]
mod ready;
#[cfg(any(feature = "native", test))]
mod repo_registry;
#[cfg(any(feature = "native", test))]
mod rest;
#[cfg(any(feature = "native", test))]
mod rest_card;
#[cfg(any(feature = "native", test))]
mod store;
#[cfg(any(feature = "native", test))]
mod tools;
#[cfg(any(feature = "native", test))]
mod transport;
#[cfg(any(feature = "native", test))]
mod typed;
#[cfg(any(feature = "native", test))]
mod workspace;

#[cfg(test)]
mod tests;

#[cfg(any(feature = "native", test))]
#[cfg(feature = "native")]
pub use native::DynaGithubNativePlugin;
