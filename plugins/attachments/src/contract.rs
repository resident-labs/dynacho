use nacho_contracts::llm::ImageAttachment;
use serde::{Deserialize, Serialize};

pub const SERVICE_FILE_STORE: &str = "service.file_store";
pub const SERVICE_ATTACHMENTS: &str = "service.attachments";
pub const MAX_INLINE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_INLINE_IMAGES: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPathReq {
    pub session_id: String,
    pub scope_id: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveForSessionReq {
    pub id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveForSessionRes {
    pub session_path: String,
    pub host_path: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachFromSessionReq {
    pub session_id: String,
    pub scope_id: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareTurnReq {
    pub session_id: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    #[serde(default)]
    pub supports_vision: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareTurnRes {
    pub prompt_suffix: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
}
