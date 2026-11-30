#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::services;

pub const ID: &str = "dyna.context";
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_context";
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const PROVIDES: [&str; 1] = [SERVICE];
#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub const REQUIRES: [&str; 1] = [services::STORAGE];
pub const TOPIC_SYSTEM_PROMPT: &str = "agent.system_prompt";
pub const SYSTEM_PROMPT_PRIORITY: i32 = 60;
pub const TOOL_CONTEXT_SHOW: &str = "context_show";

pub(crate) const SERVICE_ROOMS: &str = "service.dyna_rooms";
pub(crate) const SERVICE_RESPONSIBILITIES: &str = "service.dyna_responsibilities";
pub(crate) const SERVICE_MODEL_POOL: &str = "service.dyna_model_pool";
