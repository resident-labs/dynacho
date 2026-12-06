pub const ID: &str = "dyna.machines";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SERVICE: &str = "service.machines";
pub const STORAGE: &str = "service.storage";
pub const UI_SHELL: &str = "service.ui.shell";
pub const PROVIDES: &[&str] = &[SERVICE];
pub const REQUIRES: &[&str] = &[STORAGE];

pub const STORAGE_NAMESPACE: &str = "dyna_machines";
pub const MACHINE_KEY_PREFIX: &str = "machine:";
pub const PROBE_KEY_PREFIX: &str = "probe:";
