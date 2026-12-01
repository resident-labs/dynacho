#![forbid(unsafe_code)]

pub mod archive;
pub mod error;
pub mod hash;
pub mod lease;
pub mod types;
pub mod validate;

#[cfg(test)]
mod tests;

pub use archive::{base64_decode, base64_encode, build_tar};
pub use error::ImageError;
pub use hash::{image_tag, lookup_base_def, resolve_base_tag, resolve_image_tag, tree_id};
pub use lease::{can_acquire_lease, compute_ensure_state, is_lease_active, lease_ttl_secs};
pub use types::{
    BaseImageRef, BuildLease, CONTAINERFILE, DEFAULT_BUILD_TIMEOUT_MS, DEFAULT_SCOPE, EnsureState,
    FileEncoding, FileEntry, HostBuildRecord, HostBuildStatus, ImageFiles, ImageMeta, ImageSummary,
    LEASE_GRACE_SECS, MAX_IMAGE_BYTES, MAX_IMAGES_PER_ROOM, MAX_LEASE_TTL_SECS, MAX_ROOM_BYTES,
    def_key, host_build_key, normalize_scope,
};
pub use validate::{
    check_recipe, check_scope_limits, validate_build_arg, validate_files, validate_name,
    validate_path, validate_scope,
};
