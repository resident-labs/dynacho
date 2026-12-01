#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod applied;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub use api::ClientConfig;
#[cfg(feature = "native")]
pub use native::DynaLinkClientPlugin;
