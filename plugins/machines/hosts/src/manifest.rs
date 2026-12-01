use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.compute-hosts";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const PROVIDES: [&str; 1] = [dyna_compute_hosts_contracts::COMPUTE_HOSTS];
pub(crate) const REQUIRES: [&str; 3] = [
    services::STORAGE,
    services::SHELL_LOCAL,
    services::TIMER,
];
pub(crate) const NAMESPACE: &str = "compute_hosts";
pub(crate) const LEGACY_SSH_NAMESPACE: &str = "compute_host_ssh";
pub(crate) const HOSTS_KEY: &str = "hosts";
pub(crate) const RESERVATIONS_KEY: &str = "reservations";
pub(crate) const AGENTS_OVERRIDES_KEY: &str = "agents_overrides";
pub(crate) const CONFIGS_KEY: &str = "ssh_hosts";
pub(crate) const LOCAL_ENABLED_KEY: &str = "local_enabled";
pub(crate) const FORWARDS_PREFIX: &str = "forwards:";
pub(crate) const LOCAL_ID: &str = "local";
pub(crate) const LOCAL_LABEL: &str = "This machine";
pub(crate) const PROBE_TIMEOUT_MS: u64 = 15_000;
pub(crate) const TUNNEL_DIR: &str = "/tmp/nacho-podman-tunnels";
pub(crate) const TOPIC_FORWARD_SWEEP: &str = "dyna.compute_hosts.forward_sweep";
pub(crate) const FORWARD_SWEEP_TIMER_ID: &str = "dyna.compute_hosts.forward_sweep";
pub(crate) const FORWARD_SWEEP_INTERVAL_MS: u64 = 60_000;
