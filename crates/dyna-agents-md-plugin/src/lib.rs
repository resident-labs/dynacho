#![forbid(unsafe_code)]

#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod handler;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod models;
#[cfg(feature = "native")]
mod native;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, SYSTEM_PROMPT_PRIORITY, TOPIC_SYSTEM_PROMPT};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::{
    AgentsMdConfig, DEFAULT_MAX_BYTES_PER_FILE, SystemPromptPayload, SystemPromptSection,
};
#[cfg(feature = "native")]
pub use native::DynaAgentsMdNativePlugin;
