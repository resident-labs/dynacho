#[cfg(any(target_arch = "wasm32", feature = "native"))]
use dyna_session_contracts::SESSION_TREE;
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::services;

pub const ID: &str = "dyna.context";
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_context";
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const PROVIDES: [&str; 1] = [SERVICE];
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const REQUIRES: [&str; 3] = [services::STORAGE, SESSION_TREE, services::TOOLS];
pub const TOPIC_SYSTEM_PROMPT: &str = "agent.system_prompt";
pub const SYSTEM_PROMPT_PRIORITY: i32 = 60;
