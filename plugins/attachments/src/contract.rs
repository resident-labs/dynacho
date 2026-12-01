use nacho_contracts::file_store::AttachmentRef;
use nacho_contracts::llm::ImageAttachment;
use serde::{Deserialize, Serialize};

pub const SERVICE_ATTACHMENTS: &str = "service.attachments";
pub const MAX_INLINE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_INLINE_IMAGES: usize = 10;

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
