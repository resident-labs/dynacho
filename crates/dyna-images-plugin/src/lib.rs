#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod build;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod podman;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod reconcile;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use api::caller_policy;
#[cfg(feature = "native")]
pub use native::DynaImagesNativePlugin;
