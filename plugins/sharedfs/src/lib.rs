#![forbid(unsafe_code)]

mod api;
mod forward;
mod host;
mod manifest;
mod native;
mod scripts;
mod store;
mod types;

#[cfg(test)]
mod tests;

pub use native::DynaSharedFsNativePlugin;
pub use types::{
    AssignReq, AssignRes, HeartbeatHostReq, HeartbeatHostRes, HostMountStatus, PathForReq,
    PathForRes, PodmanMountState, SharedFsConfig, StatusRes, UninstallRes,
};
