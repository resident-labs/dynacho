#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(feature = "native", test))]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod shell;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod view;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, SERVICE};
#[cfg(feature = "native")]
pub use native::DynaHomeNativePlugin;
