use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::llm::ImageAttachment;

const MAX_IMAGES: usize = 4;
const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ID_BYTES: usize = 128;
const MAX_NAME_BYTES: usize = 256;
const MAX_BASE64_BYTES: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;

pub(crate) fn canonical_image_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    match base.to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

pub(crate) fn validate_mcp_images(images: &[ImageAttachment]) -> Vec<ImageAttachment> {
    if images.is_empty() || images.len() > MAX_IMAGES {
        return Vec::new();
    }
    let mut validated = Vec::with_capacity(images.len());
    let mut total_bytes: usize = 0;
    for image in images {
        let Some((clean, decoded_len)) = validate_one(image) else {
            return Vec::new();
        };
        total_bytes = total_bytes.saturating_add(decoded_len);
        if total_bytes > MAX_TOTAL_IMAGE_BYTES {
            return Vec::new();
        }
        validated.push(clean);
    }
    validated
}

fn validate_one(image: &ImageAttachment) -> Option<(ImageAttachment, usize)> {
    let id = image.id.trim();
    let name = image.name.trim();
    if id.is_empty() || id.len() > MAX_ID_BYTES || name.is_empty() || name.len() > MAX_NAME_BYTES {
        return None;
    }
    let mime = canonical_image_mime(&image.mime_type)?;
    let encoded = image.data_base64.as_str();
    if encoded.is_empty() || encoded.len() > MAX_BASE64_BYTES {
        return None;
    }
    let decoded = STANDARD.decode(encoded.as_bytes()).ok()?;
    if decoded.is_empty() || decoded.len() > MAX_IMAGE_BYTES || !matches_magic_bytes(mime, &decoded)
    {
        return None;
    }
    let len = decoded.len();
    Some((
        ImageAttachment {
            id: id.to_owned(),
            name: name.to_owned(),
            mime_type: mime.to_owned(),
            size_bytes: len as u64,
            data_base64: image.data_base64.clone(),
        },
        len,
    ))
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
