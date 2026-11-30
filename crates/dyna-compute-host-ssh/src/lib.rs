#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod shell;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod store;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub use api::caller_policy;
#[cfg(feature = "native")]
pub use native::ComputeHostSshNativePlugin;
