use nacho_contracts::services;

pub(crate) const ID: &str = "nacho.runtime.podman";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.runtime.podman";
pub(crate) const RUNTIME_ID: &str = "podman";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 5] = [
    services::STORAGE,
    services::RUNTIMES,
    services::HTTP,
    services::COMPUTE_HOSTS,
    services::SHELL_LOCAL,
];
pub(crate) const NAMESPACE: &str = "runtime_podman";
pub(crate) const CONFIG_KEY: &str = "config";
pub(crate) const BOX_KEY_PREFIX: &str = "box:";
pub(crate) const SSH_PROVIDER_SERVICE: &str = "service.compute_host.ssh";
pub(crate) const LOCAL_HOST_ID: &str = "local";
pub(crate) const TUNNEL_DIR: &str = "/tmp/nacho-podman-tunnels";
pub(crate) const WORKSPACE_PATH: &str = "/box/workspace";
