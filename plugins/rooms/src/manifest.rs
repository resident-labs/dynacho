use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.rooms";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_rooms";
pub const PROVIDES: [&str; 3] = [SERVICE, SESSION_INBOX, SESSION_TREE];
pub const REQUIRES: [&str; 2] = [services::STORAGE, services::SESSION];

pub const OPS_SERVICE: &str = "service.dyna_ops";
pub const PROFILES_SERVICE: &str = "service.dyna_profiles";
pub const ATTACHMENTS_SERVICE: &str = "service.attachments";
pub const RUNTIMES_SERVICE: &str = services::RUNTIMES;
pub const PODMAN_SERVICE: &str = "service.runtime.podman";
pub const TOPIC_ACCOUNT_SWITCH: &str = dyna_accounts_contracts::TOPIC_ACCOUNT_SWITCH;
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const TOPIC_SESSION_STEP: &str = "session.step";
pub const TOPIC_SESSION_TURN_SETTLED: &str = "session.turn_settled";
pub const TOPIC_ROOMS_TICK: &str = "dyna.rooms.tick";
pub const TOPIC_ROOMS_BATCH: &str = "dyna.rooms.batch";
pub const TOPIC_ROOM_PAUSED: &str = "dyna.room.paused";
pub const TICK_TIMER_ID: &str = "dyna.rooms.tick";
pub const TICK_INTERVAL_MS: u64 = 60_000;
pub const TOPIC_PRE_MODEL_APPLIED: &str = "dyna.link.pre_model_applied";
