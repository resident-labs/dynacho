use nacho_contracts::services;

pub const ID: &str = "dyna.ci";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_ci";
pub const SERVICE_DYNA_IMAGES: &str = "service.dyna_images";
pub const NAMESPACE: &str = "dyna.ci";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 6] = [
    services::STORAGE,
    dyna_compute_hosts_contracts::COMPUTE_HOSTS,
    services::GITHUB,
    services::HTTP,
    services::TIMER,
    SERVICE_DYNA_IMAGES,
];

pub const TOPIC_CI_TICK: &str = "dyna.ci.tick";
pub const TICK_TIMER_ID: &str = "dyna.ci.tick";
pub const TICK_INTERVAL_MS: u64 = 30_000;

pub const KEY_REPOS: &str = "repos";
pub const KEY_HOSTS: &str = "hosts";
