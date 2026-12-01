use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.compute-hosts";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const PROVIDES: [&str; 1] = [dyna_compute_hosts_contracts::COMPUTE_HOSTS];
pub(crate) const REQUIRES: [&str; 1] = [services::STORAGE];
pub(crate) const NAMESPACE: &str = "compute_hosts";
pub(crate) const HOSTS_KEY: &str = "hosts";
pub(crate) const RESERVATIONS_KEY: &str = "reservations";
pub(crate) const AGENTS_OVERRIDES_KEY: &str = "agents_overrides";
pub(crate) const LOCAL: &str = "local";
