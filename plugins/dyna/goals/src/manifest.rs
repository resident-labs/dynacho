use dyna_session_contracts::SESSION_TREE;
use nacho_contracts::services;

pub const ID: &str = "dyna.goals";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_goals";
pub const RESP_SERVICE: &str = "service.dyna_responsibilities";
pub const TOPIC_TRANSFERRED: &str = "responsibilities.transferred";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 2] = [services::STORAGE, SESSION_TREE];
