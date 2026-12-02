use nacho_contracts::services;

pub const ID: &str = "dyna.profiles";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_profiles";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 2] = [services::STORAGE, ACCOUNTS_SERVICE];

pub const NAMESPACE: &str = "dyna_profiles";
pub const ACCOUNTS_SERVICE: &str = dyna_accounts_contracts::ACCOUNTS_SERVICE;
pub const POOL_SERVICE: &str = "service.dyna_model_pool";
pub const OPS_SERVICE: &str = "service.dyna_ops";
pub const LINK_SERVICE: &str = "service.dyna_link";
pub const TOPIC_LINK_READY: &str = "dyna.link.ready";
pub const EDIT_KIND: &str = "profiles.edit";
pub const SYSTEM_PROMPT_PRIORITY: i32 = 55;
pub const PRE_TURN_RESOLVE_PRIORITY: i32 = 0;
pub const PRE_TURN_RESTORE_PRIORITY: i32 = 8;
