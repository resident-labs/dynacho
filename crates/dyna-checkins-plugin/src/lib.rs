#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod models;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod plan;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use api::caller_policy;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, SERVICE, TOPIC_TICK};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::{CheckinState, CheckinsConfig, StatusReq, StatusRes, TickReq, TickRes};
#[cfg(feature = "native")]
pub use native::DynaCheckinsNativePlugin;
