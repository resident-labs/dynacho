use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.sharedfs";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.dyna_sharedfs";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 4] = [
    services::STORAGE,
    dyna_compute_hosts_contracts::COMPUTE_HOSTS,
    SSH_PROVIDER_SERVICE,
    services::SHELL_LOCAL,
];
pub(crate) const NAMESPACE: &str = "dyna_sharedfs";
pub(crate) const CONFIG_KEY: &str = "config";
pub(crate) const ASSIGN_PREFIX: &str = "assign:";
pub(crate) const HOST_PREFIX: &str = "host:";
pub(crate) const SSH_PROVIDER_SERVICE: &str = "service.compute_host.ssh";
pub(crate) const PODMAN_SERVICE: &str = "service.runtime.podman";
pub(crate) const LOCAL_HOST_ID: &str = "local";
pub(crate) const CONTAINER_SHARED_PATH: &str = "/box/shared";
pub(crate) const SERVER_UNIT: &str = "dynacho-share-server.service";
pub(crate) const MOUNT_UNIT: &str = "dynacho-sharefs.service";
pub(crate) const FORWARD_UNIT_PREFIX: &str = "dynacho-sharefs-fwd-";
pub(crate) const SHARE_DOWN_EXIT: i32 = 253;
pub(crate) const SHARE_UNMOUNTABLE_EXIT: i32 = 2;
