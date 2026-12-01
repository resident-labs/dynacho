#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::services;

pub const ID: &str = "dyna.agents-md";
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const VERSION: &str = "0.1.0";
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const PROVIDES: [&str; 0] = [];
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const REQUIRES: [&str; 3] = [services::STORAGE, services::FS_LOCAL, services::PROJECTS];
pub const TOPIC_SYSTEM_PROMPT: &str = "agent.system_prompt";
pub const SYSTEM_PROMPT_PRIORITY: i32 = 15;
