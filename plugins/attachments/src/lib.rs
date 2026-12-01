#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub mod contract;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use contract::{
    AttachFromSessionReq, MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES, PrepareTurnReq,
    PrepareTurnRes, SERVICE_ATTACHMENTS,
};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use nacho_contracts::file_store::{
    AttachmentRef, ImportPathReq, ResolveForSessionReq, ResolveForSessionRes,
};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use nacho_contracts::services::FILE_STORE as SERVICE_FILE_STORE;
#[cfg(feature = "native")]
pub use native::DynaAttachmentsNativePlugin;
