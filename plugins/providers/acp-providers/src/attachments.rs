use nacho_contracts::file_store::{
    AttachmentMeta, AttachmentRef, GetMetaReq, ReadBytesReq, ReadBytesRes, ResolveForSessionReq,
    ResolveForSessionRes,
};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;

use crate::host::{Host, call_json};

const MAX_INLINE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_INLINE_IMAGES: usize = 10;

#[derive(Clone, Copy)]
pub(crate) enum InlineMode {
    None,
    ResolveFirst,
    MetadataFirst,
}

impl InlineMode {
    pub(crate) fn for_steer(vision: bool, defer_paths: bool) -> Self {
        match (vision, defer_paths) {
            (false, _) => Self::None,
            (true, false) => Self::ResolveFirst,
            (true, true) => Self::MetadataFirst,
        }
    }
}

pub(crate) async fn resolve_attachments<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    attachments: Vec<AttachmentRef>,
    inline_mode: InlineMode,
    existing_images: usize,
) -> (String, Vec<ImageAttachment>) {
    if attachments.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut entries = Vec::new();
    let mut images = Vec::new();
    for att in attachments {
        let inline = existing_images + images.len() < MAX_INLINE_IMAGES;
        if inline
            && matches!(inline_mode, InlineMode::MetadataFirst)
            && let Some(img) = inline_before_offer(host, session_id, &att.id).await
        {
            images.push(img);
            continue;
        }
        let Some(resolved) = resolve_one(host, session_id, &att.id).await else {
            entries.push(unreadable_entry(&att));
            continue;
        };
        if inline
            && matches!(inline_mode, InlineMode::ResolveFirst)
            && let Some(img) = read_image(host, &att.id, &resolved, None).await
        {
            images.push(img);
            continue;
        }
        let Some(session_path) = resolved
            .session_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
        else {
            entries.push(unreadable_entry(&att));
            continue;
        };
        entries.push(format!(
            "{} ({}, {})",
            session_path,
            format_file_size(resolved.size_bytes),
            resolved.mime_type
        ));
    }
    let suffix = if entries.is_empty() {
        String::new()
    } else {
        format!("[Attachments: {}]", entries.join(", "))
    };
    (suffix, images)
}

pub(crate) fn append_suffix(prompt: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        return prompt.to_owned();
    }
    if prompt.is_empty() {
        return suffix.to_owned();
    }
    format!("{prompt}\n\n{suffix}")
}

async fn inline_before_offer<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    id: &str,
) -> Option<ImageAttachment> {
    if session_id.trim().is_empty() {
        return None;
    }
    let meta: AttachmentMeta = call_json(
        host,
        services::FILE_STORE,
        "get_meta",
        &GetMetaReq { id: id.to_owned() },
    )
    .await
    .ok()?;
    if meta.id != id {
        return None;
    }
    let resolved = ResolveForSessionRes {
        session_path: None,
        name: meta.name,
        mime_type: meta.mime_type,
        size_bytes: meta.size_bytes,
    };
    read_image(host, id, &resolved, Some(meta.size_bytes)).await
}

async fn read_image<H: Host + ?Sized>(
    host: &H,
    id: &str,
    resolved: &ResolveForSessionRes,
    exact_size: Option<u64>,
) -> Option<ImageAttachment> {
    if !is_inline_image_mime(&resolved.mime_type)
        || resolved.size_bytes == 0
        || resolved.size_bytes > MAX_INLINE_IMAGE_BYTES
    {
        return None;
    }
    let req = ReadBytesReq {
        id: id.to_owned(),
        max_bytes: exact_size.unwrap_or(MAX_INLINE_IMAGE_BYTES),
    };
    let data: ReadBytesRes = call_json(host, services::FILE_STORE, "read_bytes", &req)
        .await
        .ok()?;
    if data.size_bytes == 0
        || data.size_bytes > MAX_INLINE_IMAGE_BYTES
        || data.bytes_base64.is_empty()
        || exact_size.is_some_and(|n| data.size_bytes != n)
    {
        return None;
    }
    Some(ImageAttachment {
        id: id.to_owned(),
        name: resolved.name.clone(),
        mime_type: normalized_mime(&resolved.mime_type).to_owned(),
        size_bytes: data.size_bytes,
        data_base64: data.bytes_base64,
    })
}

async fn resolve_one<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    id: &str,
) -> Option<ResolveForSessionRes> {
    let req = ResolveForSessionReq {
        id: id.to_owned(),
        session_id: session_id.to_owned(),
    };
    call_json(host, services::FILE_STORE, "resolve_for_session", &req)
        .await
        .ok()
}

fn normalized_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

fn is_inline_image_mime(mime: &str) -> bool {
    matches!(
        normalized_mime(mime).to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
    )
}

fn unreadable_entry(att: &AttachmentRef) -> String {
    format!(
        "{} ({}, {}, not readable here)",
        att.name,
        format_file_size(att.size_bytes),
        att.mime_type
    )
}

fn format_file_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        let mb = (bytes as f64) / (1024.0 * 1024.0);
        format!("{mb:.1} MB")
    } else if bytes >= 1024 {
        let kb = bytes.div_ceil(1024);
        format!("{kb} KB")
    } else {
        format!("{bytes} B")
    }
}
