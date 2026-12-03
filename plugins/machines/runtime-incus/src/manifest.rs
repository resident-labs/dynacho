use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.runtime-incus";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.runtime.incus";
pub(crate) const RUNTIME_ID: &str = "incus";
pub(crate) const UI_SHELL: &str = "service.ui.shell";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 5] = [
    services::STORAGE,
    services::RUNTIMES,
    services::HTTP,
    services::TIMER,
    UI_SHELL,
];
pub(crate) const NAMESPACE: &str = "runtime_incus";
pub(crate) const CONFIG_KEY: &str = "config";
pub(crate) const CLUSTER_SNAPSHOT_KEY: &str = "cluster_snapshot";
pub(crate) const INSTANCE_KEY_PREFIX: &str = "instance:";
pub(crate) const DEFAULT_PROJECT: &str = "default";
pub(crate) const DEFAULT_PROFILE: &str = "default";
pub(crate) const DEFAULT_IMAGE: &str = "ubuntu:24.04";
pub(crate) const DEFAULT_IMAGE_SERVER: &str = "https://docker.io";
pub(crate) const DEFAULT_WORKSPACE_DIR: &str = "/workspace";
pub(crate) const DEFAULT_IDLE_STOP_SECS: u64 = 600;
pub(crate) const DEFAULT_MAX_CONCURRENT: u32 = 8;
pub(crate) const DEFAULT_CPU_MILLI: u32 = 4_000;
pub(crate) const DEFAULT_MEMORY_MB: u64 = 8_192;
pub(crate) const DEFAULT_PIDS: u32 = 4_096;
pub(crate) const DEFAULT_OPERATION_TIMEOUT_SECS: u64 = 60;
pub(crate) const TOPIC_SWEEP: &str = "runtime_incus.sweep";
pub(crate) const SWEEP_TIMER_ID: &str = "runtime_incus.sweep";
pub(crate) const SWEEP_INTERVAL_MS: u64 = 60_000;
