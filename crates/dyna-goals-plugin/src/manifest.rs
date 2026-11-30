use nacho_contracts::services;

pub const ID: &str = "dyna.goals";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_goals";
pub const ROOMS_SERVICE: &str = "service.dyna_rooms";
pub const RESP_SERVICE: &str = "service.dyna_responsibilities";
pub const LINK_SERVICE: &str = "service.dyna_link";
pub const TOPIC_TRANSFERRED: &str = "responsibilities.transferred";
pub const TOPIC_LINK_READY: &str = "dyna.link.ready";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];
