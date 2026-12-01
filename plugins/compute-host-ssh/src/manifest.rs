use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.compute-host-ssh";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.compute_host.ssh";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 3] = [
    services::STORAGE,
    dyna_compute_hosts_contracts::COMPUTE_HOSTS,
    services::SHELL_LOCAL,
];
pub(crate) const NAMESPACE: &str = "compute_host_ssh";
pub(crate) const CONFIGS_KEY: &str = "ssh_hosts";
pub(crate) const LOCAL_ENABLED_KEY: &str = "local_enabled";
pub(crate) const LOCAL_ID: &str = "local";
pub(crate) const LOCAL_LABEL: &str = "This machine";
pub(crate) const PROBE_TIMEOUT_MS: u64 = 15_000;
