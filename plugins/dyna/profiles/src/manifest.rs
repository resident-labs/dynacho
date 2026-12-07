use nacho_contracts::services;

pub const ID: &str = "dyna.profiles";
pub const VERSION: &str = "0.1.0";
pub use dyna_session_contracts::PROFILES_SERVICE as SERVICE;
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 2] = [services::STORAGE, ACCOUNTS_SERVICE];

pub const NAMESPACE: &str = "dyna_profiles";
pub const ACCOUNTS_SERVICE: &str = dyna_accounts_contracts::ACCOUNTS_SERVICE;
pub const TOPIC_APPROVAL_CHECK: &str = "dyna.approval.check";
pub const TOPIC_PROFILES_LOOKUP: &str = "dyna.profiles.lookup";
pub const TOPIC_PROFILES_CHANGED: &str = "dyna.profiles.changed";
pub const EDIT_KIND: &str = "profiles.edit";
pub const SYSTEM_PROMPT_PRIORITY: i32 = 55;
pub const PRE_TURN_RESOLVE_PRIORITY: i32 = 0;
pub const PRE_TURN_RESTORE_PRIORITY: i32 = 8;
