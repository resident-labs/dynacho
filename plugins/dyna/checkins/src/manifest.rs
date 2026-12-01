use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.checkins";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_checkins";
pub const RESP_SERVICE: &str = "service.dyna_responsibilities";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 4] = [services::STORAGE, services::TIMER, SESSION_INBOX, SESSION_TREE];
pub const TOPIC_TICK: &str = "dyna.checkins.tick";
pub const TICK_TIMER_ID: &str = "dyna.checkins.tick";

pub const DEFAULT_STALL_MS: i64 = 10 * 60 * 1000;
pub const DEFAULT_CHECKIN_INTERVAL_MS: i64 = 30 * 60 * 1000;
pub const DEFAULT_ESCALATE_MS: i64 = 60 * 60 * 1000;
pub const DEFAULT_TICK_INTERVAL_MS: u64 = 60_000;
