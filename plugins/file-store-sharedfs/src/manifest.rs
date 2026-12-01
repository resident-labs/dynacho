use nacho_contracts::services;

use crate::contract::SERVICE_FILE_STORE;

pub const ID: &str = "dyna.file-store-sharedfs";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = SERVICE_FILE_STORE;
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];
pub const FILE_STORE_NS: &str = "file_store";
pub const CONFIG_NS: &str = "dyna_file_store_sharedfs";
pub const CONFIG_KEY: &str = "config";
pub const SHAREDFS_NS: &str = "dyna_sharedfs";
pub const SHAREDFS_CONFIG_KEY: &str = "config";
pub const SHAREDFS_ASSIGN_PREFIX: &str = "assign:";
pub const PODMAN_SERVICE: &str = "service.runtime.podman";
pub const CONTAINER_SHARED_PREFIX: &str = "/box/shared/";
pub const DEFAULT_SERVER_ROOT: &str = "/var/lib/dynacho/sharedfs";
