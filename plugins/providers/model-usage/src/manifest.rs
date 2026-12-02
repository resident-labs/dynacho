use nacho_contracts::services;

pub const ID: &str = "dyna.model-usage";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_model_usage";
pub const UI_SHELL: &str = "service.ui.shell";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 4] = [
    services::STORAGE,
    services::HTTP,
    services::TIMER,
    UI_SHELL,
];

pub const NAMESPACE: &str = "dyna.model_usage";
pub const SOURCE_KEY_PREFIX: &str = "source:";
pub const SNAPSHOT_KEY_PREFIX: &str = "snapshot:";
pub const SETTINGS_KEY: &str = "settings";
pub const META_RECHECK_KEY: &str = "meta:recheck_pending";

pub const POLL_TIMER_ID: &str = "dyna.model_usage.poll";
pub const TOPIC_POLL: &str = "dyna.model_usage.poll";
pub const TOPIC_REFRESH_REQUESTED: &str = "dyna.model_usage.refresh_requested";

pub const PRESET_PERFORMANCE_SECS: u64 = 60;
pub const PRESET_BALANCED_SECS: u64 = 300;
pub const PRESET_BATTERY_SAVER_SECS: u64 = 900;
pub const FAILED_RECHECK_DELAY_SECS: u64 = 30;
pub const DISABLED_IDLE_CHECK_SECS: u64 = 60;

pub const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
