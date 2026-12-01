#![forbid(unsafe_code)]

mod api;
mod fs_ops;
mod host;
mod manifest;
mod native;
mod store;
mod types;

#[cfg(test)]
mod tests;

pub use manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
pub use nacho_contracts::file_store::{
    AttachmentMeta, AttachmentRef, DeleteFileReq, GetMetaReq, ImportPathReq, MAX_FILE_BYTES,
    PutFileReq, ResolveForSessionReq, ResolveForSessionRes, ResolveLocalReq, ResolveLocalRes,
};
pub use native::DynaFileStoreSharedFsNativePlugin;
pub use types::{DeleteFileRes, FileStoreSharedFsConfig};
