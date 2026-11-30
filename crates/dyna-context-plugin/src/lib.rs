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
mod render;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod time;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use api::caller_policy;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, SERVICE, SYSTEM_PROMPT_PRIORITY, TOPIC_SYSTEM_PROMPT};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::{
    ContextConfig, ProfileEntry, RenderedSection, SetProfilesReq, SetProfilesRes, ShowReq, ShowRes,
    SystemPromptPayload, SystemPromptSection,
};
#[cfg(feature = "native")]
pub use native::DynaContextNativePlugin;
