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
    AttachFromSessionReq, AttachmentRef, ImportPathReq, MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES,
    PrepareTurnReq, PrepareTurnRes, ResolveForSessionReq, ResolveForSessionRes,
    SERVICE_ATTACHMENTS, SERVICE_FILE_STORE,
};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
#[cfg(feature = "native")]
pub use native::DynaAttachmentsNativePlugin;
