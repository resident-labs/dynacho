use nacho_contracts::llm::ImageAttachment;
use nacho_tools_core::tool_images::{
    MAX_TOOL_RESULT_IMAGES, MAX_TOOL_RESULT_TOTAL_IMAGE_BYTES, canonical_image_mime,
    validate_tool_images,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::HostError;

#[derive(Default)]
pub(crate) struct RunImages {
    detached: bool,
    images: Vec<ImageAttachment>,
    total_bytes: usize,
    next_seq: u32,
}

#[derive(Deserialize)]
struct ReturnImageParams {
    mime_type: String,
    data_base64: String,
    #[serde(default)]
    name: Option<String>,
}

impl RunImages {
    pub(crate) fn add(&mut self, run_id: &str, params: Value) -> Result<Value, HostError> {
        if self.detached {
            return Err(HostError::new(
                "image_return_inline_only",
                "tools.returnImage is only available during inline code_exec runs.",
            ));
        }
        let parsed: ReturnImageParams = serde_json::from_value(params).map_err(|_| {
            HostError::new(
                "invalid_params",
                "tools.returnImage expects { mime_type, data_base64, name }.",
            )
        })?;
        if self.images.len() >= MAX_TOOL_RESULT_IMAGES {
            return Err(HostError::new(
                "image_limit_exceeded",
                format!("At most {MAX_TOOL_RESULT_IMAGES} images may be returned per run."),
            ));
        }
        let seq = self.next_seq;
        let id = image_id(run_id, seq);
        let name = default_or_trimmed_name(parsed.name.as_deref(), &parsed.mime_type, seq);
        let mut candidate = ImageAttachment {
            id: id.clone(),
            name,
            mime_type: parsed.mime_type,
            size_bytes: 0,
            data_base64: parsed.data_base64,
        };
        validate_tool_images(std::slice::from_mut(&mut candidate)).map_err(map_validation_error)?;
        let decoded_len = usize::try_from(candidate.size_bytes).unwrap_or(usize::MAX);
        let next_total = self.total_bytes.saturating_add(decoded_len);
        if next_total > MAX_TOOL_RESULT_TOTAL_IMAGE_BYTES {
            return Err(HostError::new(
                "image_limit_exceeded",
                "Total returned images exceed the 4 MiB decoded limit for this run.",
            ));
        }
        self.next_seq = self.next_seq.saturating_add(1);
        self.total_bytes = next_total;
        let reply = json!({
            "ok": true,
            "id": &candidate.id,
            "name": &candidate.name,
            "mime_type": &candidate.mime_type,
            "size_bytes": candidate.size_bytes,
        });
        self.images.push(candidate);
        Ok(reply)
    }

    pub(crate) fn take_inline(&mut self) -> Vec<ImageAttachment> {
        self.detached = true;
        self.total_bytes = 0;
        std::mem::take(&mut self.images)
    }

    pub(crate) fn discard(&mut self) -> usize {
        self.detached = true;
        self.total_bytes = 0;
        let dropped = self.images.len();
        self.images.clear();
        dropped
    }
}

fn map_validation_error(reason: String) -> HostError {
    let code = if reason.contains("size") || reason.contains("limit") {
        "image_too_large"
    } else {
        "invalid_image"
    };
    HostError::new(code, reason)
}

fn default_or_trimmed_name(name: Option<&str>, mime_type: &str, seq: u32) -> String {
    let trimmed = name.map(str::trim).unwrap_or_default();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let ext = match canonical_image_mime(mime_type) {
        Some("image/jpeg") => "jpg",
        Some("image/webp") => "webp",
        Some("image/gif") => "gif",
        _ => "png",
    };
    format!("image-{seq}.{ext}")
}

fn image_id(run_id: &str, seq: u32) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in run_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("img_{hash:08x}{seq:02x}")
}
