use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::archive::{base64_decode, base64_encode};
use crate::error::ImageError;

pub const CONTAINERFILE: &str = "Containerfile";
pub const DEFAULT_SCOPE: &str = "global";
pub const MAX_IMAGES_PER_ROOM: usize = 16;
pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_ROOM_BYTES: u64 = 128 * 1024 * 1024;
pub const DEFAULT_BUILD_TIMEOUT_MS: u64 = 600_000;
pub const LEASE_GRACE_SECS: u64 = 60;
pub const MAX_LEASE_TTL_SECS: u64 = 1_200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileEncoding {
    #[default]
    Utf8,
    Base64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub content: String,
    #[serde(default)]
    pub executable: bool,
    #[serde(default)]
    pub encoding: FileEncoding,
}

impl FileEntry {
    pub fn text(content: impl Into<String>, executable: bool) -> Self {
        Self {
            content: content.into(),
            executable,
            encoding: FileEncoding::Utf8,
        }
    }

    pub fn binary(bytes: &[u8], executable: bool) -> Self {
        Self {
            content: base64_encode(bytes),
            executable,
            encoding: FileEncoding::Base64,
        }
    }

    pub fn bytes(&self) -> Result<Vec<u8>, ImageError> {
        match self.encoding {
            FileEncoding::Utf8 => Ok(self.content.as_bytes().to_vec()),
            FileEncoding::Base64 => base64_decode(&self.content),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseImageRef {
    pub image_ref_or_name: String,
    pub build_arg: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMeta {
    pub scope: String,
    pub name: String,
    pub tree_id: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<BaseImageRef>,
    pub files: Vec<String>,
    pub total_bytes: u64,
    pub updated_at_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSummary {
    pub scope: String,
    pub name: String,
    pub tree_id: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<BaseImageRef>,
    pub file_count: usize,
    pub total_bytes: u64,
}

impl From<&ImageMeta> for ImageSummary {
    fn from(meta: &ImageMeta) -> Self {
        Self {
            scope: meta.scope.clone(),
            name: meta.name.clone(),
            tree_id: meta.tree_id.clone(),
            tag: meta.tag.clone(),
            base: meta.base.clone(),
            file_count: meta.files.len(),
            total_bytes: meta.total_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageFiles {
    pub files: BTreeMap<String, FileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostBuildRecord {
    pub host_id: String,
    pub scope: String,
    pub name: String,
    pub tag: String,
    pub built_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildLease {
    pub host_id: String,
    pub holder_id: String,
    pub scope: String,
    pub name: String,
    pub tag: String,
    pub acquired_at_secs: u64,
    pub expires_at_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnsureState {
    Ready,
    Building,
    Missing,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostBuildStatus {
    pub host_id: String,
    pub scope: String,
    pub name: String,
    pub current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_tag: Option<String>,
    pub wanted_tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_at_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

pub fn normalize_scope(scope: Option<&str>) -> String {
    match scope {
        Some(raw) if !raw.is_empty() => raw.to_owned(),
        _ => DEFAULT_SCOPE.to_owned(),
    }
}

pub fn def_key(scope: &str, name: &str) -> String {
    format!("{scope}:{name}")
}

pub fn host_build_key(host_id: &str, scope: &str, name: &str) -> String {
    format!("{host_id}:{scope}:{name}")
}
