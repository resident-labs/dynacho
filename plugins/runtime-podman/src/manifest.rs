use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.runtime-podman";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.runtime.podman";
pub(crate) const RUNTIME_ID: &str = "podman";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 10] = [
    services::STORAGE,
    services::RUNTIMES,
    services::HTTP,
    dyna_compute_hosts_contracts::COMPUTE_HOSTS,
    SSH_PROVIDER_SERVICE,
    services::SHELL_LOCAL,
    services::FS_LOCAL,
    services::PROJECTS,
    services::SESSION,
    services::TIMER,
];
pub(crate) const NAMESPACE: &str = "runtime_podman";
pub(crate) const CONFIG_KEY: &str = "config";
pub(crate) const INSTANCE_ID_KEY: &str = "instance_id";
pub(crate) const BOX_KEY_PREFIX: &str = "box:";
pub(crate) const SSH_PROVIDER_SERVICE: &str = "service.compute_host.ssh";
pub(crate) const LOCAL_HOST_ID: &str = "local";
pub(crate) const TUNNEL_DIR: &str = "/tmp/nacho-podman-tunnels";
pub(crate) const WORKSPACE_PATH: &str = "/box/workspace";
pub(crate) const TOPIC_SWEEP: &str = "dyna.runtime_podman.sweep";
pub(crate) const TOPIC_STAGE_FROM_SESSION: &str = "dyna.file_store.stage_from_session";
pub(crate) const SWEEP_TIMER_ID: &str = "dyna.runtime_podman.sweep";
pub(crate) const SWEEP_INTERVAL_MS: u64 = 300_000;
pub const REPLACED_NACHO_PLUGINS: [&str; 5] = [
    "nacho.orchestration",
    "nacho.swarm",
    "nacho.ui.sidebar",
    "nacho.ui.workbench",
    "nacho.plugin-devtools",
];
