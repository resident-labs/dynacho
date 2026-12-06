use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::llm::ImageAttachment;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::HostError;

const MAX_RUN_IMAGES: usize = 4;
const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_NAME_BYTES: usize = 256;
const MAX_BASE64_BYTES: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;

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
        if self.images.len() >= MAX_RUN_IMAGES {
            return Err(HostError::new(
                "image_limit_exceeded",
                format!("At most {MAX_RUN_IMAGES} images may be returned per run."),
            ));
        }
        let (mime, decoded_len) = validate_payload(&parsed.mime_type, &parsed.data_base64)?;
        let next_total = self.total_bytes.saturating_add(decoded_len);
        if next_total > MAX_TOTAL_IMAGE_BYTES {
            return Err(HostError::new(
                "image_limit_exceeded",
                "Total returned images exceed the 4 MiB decoded limit for this run.",
            ));
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let id = image_id(run_id, seq);
        let name = normalized_name(parsed.name.as_deref(), mime, seq)?;
        let size_bytes = decoded_len as u64;
        self.total_bytes = next_total;
        self.images.push(ImageAttachment {
            id: id.clone(),
            name: name.clone(),
            mime_type: mime.to_owned(),
            size_bytes,
            data_base64: parsed.data_base64,
        });
        Ok(json!({
            "ok": true,
            "id": id,
            "name": name,
            "mime_type": mime,
            "size_bytes": size_bytes,
        }))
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

fn validate_payload(mime_type: &str, encoded: &str) -> Result<(&'static str, usize), HostError> {
    let Some(mime) = canonical_image_mime(mime_type) else {
        return Err(HostError::new(
            "invalid_image",
            "Unsupported image mime_type; expected image/png, image/jpeg, image/webp, or image/gif.",
        ));
    };
    if encoded.is_empty() || encoded.len() > MAX_BASE64_BYTES {
        return Err(HostError::new(
            "image_too_large",
            "Image base64 payload is empty or exceeds the 2 MiB decoded limit.",
        ));
    }
    let decoded = STANDARD
        .decode(encoded.as_bytes())
        .map_err(|_| HostError::new("invalid_image", "Image contains invalid base64 data."))?;
    if decoded.is_empty() || decoded.len() > MAX_IMAGE_BYTES {
        return Err(HostError::new(
            "image_too_large",
            "Decoded image size is empty or exceeds 2 MiB.",
        ));
    }
    if !matches_magic_bytes(mime, &decoded) {
        return Err(HostError::new(
            "invalid_image",
            "Image bytes do not match the declared mime_type.",
        ));
    }
    Ok((mime, decoded.len()))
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

fn normalized_name(name: Option<&str>, mime: &str, seq: u32) -> Result<String, HostError> {
    let ext = match mime {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    };
    let trimmed = name.map(str::trim).unwrap_or_default();
    if trimmed.is_empty() {
        return Ok(format!("image-{seq}.{ext}"));
    }
    if trimmed.len() > MAX_NAME_BYTES {
        return Err(HostError::new(
            "invalid_params",
            "Image name exceeds maximum length.",
        ));
    }
    Ok(trimmed.to_owned())
}

fn image_id(run_id: &str, seq: u32) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in run_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("img_{hash:08x}{seq:02x}")
}
