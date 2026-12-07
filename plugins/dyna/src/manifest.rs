use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.rooms";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_rooms";
pub const PROVIDES: [&str; 3] = [SERVICE, SESSION_INBOX, SESSION_TREE];
pub const REQUIRES: [&str; 2] = [services::STORAGE, services::SESSION];

pub const TOPIC_APPROVAL_CHECK: &str = "dyna.approval.check";
pub const TOPIC_OP_DECIDED: &str = "dyna.op.decided";
pub const TOPIC_PROFILES_LOOKUP: &str = "dyna.profiles.lookup";
pub const TOPIC_PROFILES_CHANGED: &str = "dyna.profiles.changed";
#[allow(dead_code)]
pub const TOPIC_WORKSPACE_PREPARE: &str = "dyna.workspace.prepare";
pub const RUNTIMES_SERVICE: &str = services::RUNTIMES;
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const TOPIC_SESSION_STEP: &str = "session.step";
pub const TOPIC_SESSION_TURN_SETTLED: &str = "session.turn_settled";
pub const TOPIC_ROOMS_TICK: &str = "dyna.rooms.tick";
pub const TOPIC_ROOMS_BATCH: &str = "dyna.rooms.batch";
pub const TOPIC_ROOMS_AVAILABILITY: &str = "dyna.rooms.availability";
pub const TOPIC_ROOM_PAUSED: &str = "dyna.room.paused";
pub const TOPIC_ROOM_REPOS_UPDATED: &str = "dyna.room.repos_updated";
pub const TICK_TIMER_ID: &str = "dyna.rooms.tick";
pub const TICK_INTERVAL_MS: u64 = 60_000;

pub fn availability_timer_id(session_id: &str) -> String {
    format!("{TOPIC_ROOMS_AVAILABILITY}.{session_id}")
}
