use nacho_contracts::services;

pub const ID: &str = "dyna.responsibilities";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_responsibilities";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];

pub const TOPIC_REQUEST: &str = "dyna.responsibilities.request";
pub const TOPIC_TRANSFER: &str = "responsibilities.transfer";
pub const TOPIC_TRANSFERRED: &str = "responsibilities.transferred";
pub const TOPIC_CHECKINS_TICK: &str = "dyna.checkins.tick";
pub const CHECKINS_TICK_TIMER_ID: &str = "dyna.checkins.tick";

pub const DEFAULT_STALL_MS: i64 = 10 * 60 * 1000;
pub const DEFAULT_CHECKIN_INTERVAL_MS: i64 = 30 * 60 * 1000;
pub const DEFAULT_ESCALATE_MS: i64 = 60 * 60 * 1000;
pub const DEFAULT_TICK_INTERVAL_MS: u64 = 60_000;
