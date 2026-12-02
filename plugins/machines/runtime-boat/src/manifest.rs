use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.runtime-boat";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.runtime.boat";
pub(crate) const RUNTIME_ID: &str = "boat";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 4] = [
    services::STORAGE,
    services::RUNTIMES,
    services::HTTP,
    services::TIMER,
];
pub(crate) const NAMESPACE: &str = "runtime_boat";
pub(crate) const CONFIG_KEY: &str = "config";
pub(crate) const VM_KEY_PREFIX: &str = "vm:";
pub(crate) const DEFAULT_BASE_URL: &str = "https://boat.dev/api/v1";
pub(crate) const DEFAULT_INSTANCE_TYPE: &str = "default";
pub(crate) const DEFAULT_ENVIRONMENT: &str = "base";
pub(crate) const DEFAULT_WORKSPACE_DIR: &str = "/home/user/workspace";
pub(crate) const DEFAULT_IDLE_SLEEP_SECS: u64 = 600;
pub(crate) const DEFAULT_TTL_SECS: u64 = 3600;
pub(crate) const DEFAULT_MAX_CONCURRENT: u32 = 5;
pub(crate) const TOPIC_SWEEP: &str = "runtime_boat.sweep";
pub(crate) const SWEEP_TIMER_ID: &str = "runtime_boat.sweep";
pub(crate) const SWEEP_INTERVAL_MS: u64 = 60_000;
