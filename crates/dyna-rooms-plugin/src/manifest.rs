use nacho_contracts::services;

pub const ID: &str = "dyna.rooms";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_rooms";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];

pub const TOPIC_AGENT_PRE_MODEL: &str = "agent.pre_model";
pub const TOPIC_APPROVAL_CHECK: &str = "dyna.approval.check";
pub const TOPIC_ROOMS_TICK: &str = "dyna.rooms.tick";
pub const TICK_TIMER_ID: &str = "dyna.rooms.tick";
pub const TICK_INTERVAL_MS: u64 = 60_000;
