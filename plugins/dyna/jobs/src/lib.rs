#![forbid(unsafe_code)]

#[cfg(any(feature = "native", test))]
mod activity;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(any(feature = "native", test))]
mod boxed_tools;
#[cfg(any(feature = "native", test))]
mod code;
#[cfg(feature = "native")]
mod declaration;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manage;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod poll;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod run;
#[cfg(any(feature = "native", test))]
mod sandbox;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod shell;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod state;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod text;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod tools;

#[cfg(test)]
mod tests;

#[cfg(feature = "native")]
pub use native::DynaJobsNativePlugin;
