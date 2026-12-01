use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::file_store::{
    AttachmentRef, ImportPathReq, ResolveForSessionReq, ResolveForSessionRes,
};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;
use serde_json::Value;

use crate::contract::{
    AttachFromSessionReq, MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES, PrepareTurnReq,
    PrepareTurnRes,
};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::SERVICE;

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    match method {
        "attach_from_session" => encode(&attach_from_session(host, decode(input)?).await?),
        "prepare_turn" => encode(&prepare_turn(host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SERVICE}.{method}"),
        )),
    }
}

async fn attach_from_session<H: Host + ?Sized>(
    host: &H,
    req: AttachFromSessionReq,
) -> Result<AttachmentRef, HostError> {
    if req.session_id.trim().is_empty()
        || req.scope_id.trim().is_empty()
        || req.path.trim().is_empty()
    {
        return Err(HostError::new(
            "invalid_input",
            "session_id, scope_id, and path are required",
        ));
    }
    let import_req = ImportPathReq {
        session_id: req.session_id,
        scope_id: req.scope_id,
        path: req.path,
    };
    call_json(host, services::FILE_STORE, "import_path", &import_req).await
}

async fn prepare_turn<H: Host + ?Sized>(
    host: &H,
    req: PrepareTurnReq,
) -> Result<PrepareTurnRes, HostError> {
    if req.attachments.is_empty() {
        return Ok(PrepareTurnRes {
            prompt_suffix: String::new(),
            images: Vec::new(),
        });
    }
    if req.session_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "session_id is required",
        ));
    }
    let mut entries = Vec::with_capacity(req.attachments.len());
    let mut images = Vec::new();
    for att in req.attachments {
        let resolved: ResolveForSessionRes = call_json(
            host,
            services::FILE_STORE,
            "resolve_for_session",
            &ResolveForSessionReq {
                id: att.id.clone(),
                session_id: req.session_id.clone(),
            },
        )
        .await?;
        entries.push(format!(
            "{} ({}, {})",
            resolved.session_path,
            format_size(resolved.size_bytes),
            resolved.mime_type
        ));
        if req.supports_vision
            && images.len() < MAX_INLINE_IMAGES
            && resolved.size_bytes <= MAX_INLINE_IMAGE_BYTES
            && is_inline_image_mime(&resolved.mime_type)
            && let Some(bytes) = host.read_file_bounded(&resolved.host_path, MAX_INLINE_IMAGE_BYTES)
        {
            images.push(ImageAttachment {
                id: att.id,
                name: resolved.name,
                mime_type: normalized_mime(&resolved.mime_type).to_owned(),
                size_bytes: bytes.len() as u64,
                data_base64: STANDARD.encode(&bytes),
            });
        }
    }
    Ok(PrepareTurnRes {
        prompt_suffix: format!("[Attachments: {}]", entries.join(", ")),
        images,
    })
}

fn normalized_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

fn is_inline_image_mime(mime: &str) -> bool {
    let base = normalized_mime(mime);
    base.eq_ignore_ascii_case("image/png")
        || base.eq_ignore_ascii_case("image/jpeg")
        || base.eq_ignore_ascii_case("image/webp")
        || base.eq_ignore_ascii_case("image/gif")
}

fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        return format!("{bytes} B");
    }
    if bytes < MIB {
        return format!("{} KB", bytes / KIB);
    }
    let tenths = (bytes * 10) / MIB;
    format!("{}.{} MB", tenths / 10, tenths % 10)
}
