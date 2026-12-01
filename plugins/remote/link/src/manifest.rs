use nacho_contracts::services;

pub const ID: &str = "dyna.link";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_link";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];
pub const TOPIC_READY: &str = "dyna.link.ready";
pub const DEFAULT_BIND_ADDR: &str = "127.0.0.1:0";
pub const TOPIC_PRE_MODEL_APPLIED: &str = "dyna.link.pre_model_applied";
