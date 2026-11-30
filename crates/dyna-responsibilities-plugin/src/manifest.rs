use nacho_contracts::services;

pub const ID: &str = "dyna.responsibilities";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_responsibilities";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];

pub const TOPIC_TRANSFER: &str = "responsibilities.transfer";
pub const TOPIC_TRANSFERRED: &str = "responsibilities.transferred";
