#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod attachments;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod box_bridge;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod cancel;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod client;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod customizer;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod compute;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod launch;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod podman;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod stats;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod replaced;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod session_ops;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod ship;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod sweep;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod sync;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
mod tunnel;
#[cfg(all(test, feature = "native"))]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub use manifest::REPLACED_NACHO_PLUGINS;
#[cfg(feature = "native")]
pub use native::RuntimePodmanNativePlugin;
