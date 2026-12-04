#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod activity;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod client;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod cluster;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod compute;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod exec_output;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod home;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod readiness;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod sweep;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod tools;
#[cfg(all(test, feature = "native"))]
mod home_tests;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(feature = "native")]
pub use native::RuntimeIncusNativePlugin;
