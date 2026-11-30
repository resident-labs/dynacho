#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub mod api;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod integrations;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ops;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ops_open;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod transport;

#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use api::caller_policy;
#[cfg(feature = "native")]
pub use native::DynaGithubNativePlugin;
