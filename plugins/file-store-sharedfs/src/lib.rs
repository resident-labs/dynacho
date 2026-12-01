#![forbid(unsafe_code)]

mod api;
pub mod contract;
mod fs_ops;
mod host;
mod manifest;
mod native;
mod store;
mod types;

#[cfg(test)]
mod tests;

pub use contract::{
    AttachmentMeta, AttachmentRef, DeleteFileReq, DeleteFileRes, GetMetaReq, ImportPathReq,
    PutFileReq, ResolveForSessionReq, ResolveForSessionRes, ResolveLocalReq, ResolveLocalRes,
    SERVICE_FILE_STORE,
};
pub use manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
pub use native::DynaFileStoreSharedFsNativePlugin;
pub use types::FileStoreSharedFsConfig;
