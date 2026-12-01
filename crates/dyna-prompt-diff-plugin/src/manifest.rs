use nacho_contracts::services;

pub const ID: &str = "dyna.prompt-diff";
pub const SERVICE: &str = "service.dyna_prompt_diff";
pub const VERSION: &str = "0.1.0";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];
pub const TOPIC_SYSTEM_PROMPT: &str = "agent.system_prompt";
pub const TOPIC_PRE_MODEL: &str = "agent.pre_model";
pub const LINK_SERVICE: &str = "service.dyna_link";
pub const TOPIC_LINK_READY: &str = "dyna.link.ready";
pub const SYSTEM_PROMPT_PRIORITY: i32 = i32::MAX;
pub const PRE_MODEL_PRIORITY: i32 = 100;
