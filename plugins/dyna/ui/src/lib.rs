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
mod new_room;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod paused;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod plugins;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod rail;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod repos;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod rooms;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod shell;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod settings;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, ROOMS_SERVICE, SERVICE};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::UiSelection;
#[cfg(feature = "native")]
pub use native::DynaUiNativePlugin;
