use nacho_contracts::services;

pub const ID: &str = "dyna.images";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_images";
pub const NAMESPACE: &str = "dyna.images";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 3] = [
    services::STORAGE,
    dyna_compute_hosts_contracts::COMPUTE_HOSTS,
    services::TIMER,
];

pub const TOPIC_RECONCILE: &str = "dyna.images.reconcile";
pub const RECONCILE_TIMER_ID: &str = "dyna.images.reconcile";
pub const RECONCILE_INTERVAL_MS: u64 = 60_000;

pub const KEY_DEFS: &str = "defs";
pub const KEY_BUILDS: &str = "builds";
pub const KEY_PENDING: &str = "pending";
pub const BUILD_LOCK_PREFIX: &str = "build_lock:";

pub fn files_key(scope: &str, name: &str) -> String {
    format!("files:{scope}:{name}")
}

pub fn build_lock_key(host_id: &str) -> String {
    format!("{BUILD_LOCK_PREFIX}{host_id}")
}
