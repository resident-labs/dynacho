use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::llm::ImageAttachment;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::HostError;

const MAX_TOOL_RESULT_IMAGES: usize = 4;
const MAX_TOOL_RESULT_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TOOL_RESULT_TOTAL_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOOL_IMAGE_ID_BYTES: usize = 128;
const MAX_TOOL_IMAGE_NAME_BYTES: usize = 256;
const MAX_TOOL_IMAGE_BASE64_BYTES: usize = MAX_TOOL_RESULT_IMAGE_BYTES.div_ceil(3) * 4;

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
        let decoded_len = validate_image(&mut candidate)?;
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

fn validate_image(image: &mut ImageAttachment) -> Result<usize, HostError> {
    let id = image.id.trim();
    if id.is_empty() || id.len() > MAX_TOOL_IMAGE_ID_BYTES {
        return Err(HostError::new(
            "invalid_image",
            "tool image id is empty or exceeds maximum length",
        ));
    }
    let name = image.name.trim();
    if name.is_empty() || name.len() > MAX_TOOL_IMAGE_NAME_BYTES {
        return Err(HostError::new(
            "invalid_image",
            "tool image name is empty or exceeds maximum length",
        ));
    }
    let Some(mime) = canonical_image_mime(&image.mime_type) else {
        return Err(HostError::new(
            "invalid_image",
            "tool image has unsupported mime_type",
        ));
    };
    let encoded = image.data_base64.as_str();
    if encoded.is_empty() {
        return Err(HostError::new(
            "invalid_image",
            "tool image base64 payload is empty",
        ));
    }
    if encoded.len() > MAX_TOOL_IMAGE_BASE64_BYTES {
        return Err(HostError::new(
            "image_too_large",
            "tool image base64 payload exceeds size limit",
        ));
    }
    let decoded = STANDARD
        .decode(encoded.as_bytes())
        .map_err(|_| HostError::new("invalid_image", "tool image contains invalid base64 data"))?;
    if decoded.is_empty() {
        return Err(HostError::new(
            "invalid_image",
            "tool image decoded payload is empty",
        ));
    }
    if decoded.len() > MAX_TOOL_RESULT_IMAGE_BYTES {
        return Err(HostError::new(
            "image_too_large",
            "tool image decoded size exceeds 2 MiB limit",
        ));
    }
    if !matches_magic_bytes(mime, &decoded) {
        return Err(HostError::new(
            "invalid_image",
            "tool image bytes do not match declared mime_type",
        ));
    }
    image.id = id.to_owned();
    image.name = name.to_owned();
    image.mime_type = mime.to_owned();
    image.size_bytes = decoded.len() as u64;
    Ok(decoded.len())
}

fn canonical_image_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    match base.to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

fn matches_magic_bytes(canonical_mime: &str, bytes: &[u8]) -> bool {
    match canonical_mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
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
