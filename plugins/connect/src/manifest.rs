use nacho_contracts::services;

pub const ID: &str = "dyna.connect";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.connect";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 2] = [services::STORAGE, services::TIMER];
pub const SWEEP_TIMER_ID: &str = "dyna.connect.sweep";
pub const TOPIC_SWEEP: &str = "dyna.connect.sweep";
pub const TOPIC_ROUTES_UPDATED: &str = "connect.routes_updated";
pub const SWEEP_INTERVAL_MS: u64 = 300_000;
pub const DEFAULT_RELAY: &str = "https://connect.residentlabs.dev";
