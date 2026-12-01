#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod chat;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod mentions;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod panel;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod sidebar;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ui;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ui_feed;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ui_identity;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ui_session;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ui_sessions;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ui_view;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, SERVICE};
#[cfg(feature = "native")]
pub use native::DynaRoomsUiNativePlugin;
