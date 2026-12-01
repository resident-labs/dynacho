#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(test)]
mod box_tests;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod diff;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod handler;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod link;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod models;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(test)]
pub(crate) mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{
    ID, PRE_MODEL_PRIORITY, SERVICE, SYSTEM_PROMPT_PRIORITY, TOPIC_PRE_MODEL, TOPIC_SYSTEM_PROMPT,
};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::{StatusReq, StatusRes};
#[cfg(feature = "native")]
pub use native::DynaPromptDiffNativePlugin;
