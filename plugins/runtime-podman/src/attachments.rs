use nacho_contracts::agent::{PreModelPayload, RunTurnReq};
use nacho_contracts::file_store::{
    AttachmentRef, MAX_FILE_BYTES, ReadBytesReq, ReadBytesRes, ResolveForSessionReq,
    ResolveForSessionRes,
};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use nacho_durable_loop::attachments::{
    MAX_INLINE_IMAGE_BYTES, ResolvedAttachmentInput, append_attachment_suffix,
    needs_inline_image_bytes, resolve_turn_attachments,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::box_bridge::{BoxCallServiceReq, box_call_service};
use crate::host::{Gate, Host, HostError, call_json, decode, encode};
use crate::manifest::NAMESPACE;
use crate::store;

const BOX_COPY_TIMEOUT_MS: u64 = 30_000;
const VISION_KEY_PREFIX: &str = "vision:";

#[derive(Debug, Deserialize)]
struct StageFromSessionReq {
    session_id: String,
    src_path: String,
    dst_dir: String,
    dst_path: String,
    #[serde(default = "default_max_bytes")]
    max_bytes: u64,
    #[serde(default)]
    handled: bool,
}

fn default_max_bytes() -> u64 {
    MAX_FILE_BYTES
}

pub(crate) async fn intercept_stage_from_session<H: Host>(
    host: &H,
    gate: &Gate,
    data: Value,
) -> Result<Value, HostError> {
    let req: StageFromSessionReq = decode(data.clone())?;
    if req.handled || req.session_id.trim().is_empty() {
        return Ok(data);
    }
    let command = format!(
        "src={}; dst={}; [ -f \"$src\" ] && [ ! -L \"$src\" ] || {{ echo 'source must be a regular file' >&2; exit 2; }}; size=$(stat -c %s \"$src\" 2>/dev/null || stat -f %z \"$src\") || exit 1; [ \"$size\" -le {} ] || {{ echo 'file exceeds size limit' >&2; exit 3; }}; mkdir -p -- {} && cp -- \"$src\" \"$dst\"",
        shell_quote(&req.src_path),
        shell_quote(&req.dst_path),
        req.max_bytes,
        shell_quote(&req.dst_dir),
    );
    let shell_req = ShellRunReq {
        cwd: "/".to_owned(),
        command,
        timeout_ms: Some(BOX_COPY_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let bridge = BoxCallServiceReq {
        session_id: req.session_id,
        service: services::SHELL_LOCAL.to_owned(),
        method: "run".to_owned(),
        payload: serde_json::to_value(shell_req)
            .map_err(|err| HostError::new("serialize", err.to_string()))?,
    };
    let raw = match box_call_service(host, gate, bridge).await {
        Ok(val) => val,
        Err(err) => {
            return Ok(json!({
                "handled": true,
                "error_code": err.code,
                "error_message": err.message,
            }));
        }
    };
    let res: ShellRunRes = decode(raw)?;
    if res.exit_code == 0 {
        return Ok(json!({ "handled": true }));
    }
    let detail = if !res.stderr.trim().is_empty() {
        res.stderr.trim().to_owned()
    } else if !res.stdout.trim().is_empty() {
        res.stdout.trim().to_owned()
    } else {
        format!("box copy exited with status {}", res.exit_code)
    };
    let code = match res.exit_code {
        2 => "invalid_path",
        3 => "payload_too_large",
        _ => "import_failed",
    };
    Ok(json!({
        "handled": true,
        "error_code": code,
        "error_message": detail,
    }))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(crate) async fn resolve_run_turn<H: Host>(host: &H, request: &mut RunTurnReq) {
    if let Some(supports_vision) = request.supports_vision {
        let key = format!("{VISION_KEY_PREFIX}{}", request.session_id);
        let _ = store::put(host, NAMESPACE, &key, &supports_vision).await;
    }
    let attachments = std::mem::take(&mut request.attachments);
    if attachments.is_empty() {
        return;
    }
    let supports_vision = request.supports_vision.unwrap_or(false);
    let (suffix, images) = resolve_items(
        host,
        &request.session_id,
        attachments,
        supports_vision,
        request.images.len(),
    )
    .await;
    request.prompt = append_attachment_suffix(&request.prompt, &suffix);
    request.images.extend(images);
}

pub(crate) async fn intercept_pre_model<H: Host>(
    host: &H,
    data: Value,
) -> Result<Value, HostError> {
    let mut payload: PreModelPayload = decode(data.clone())?;
    if !payload.messages.iter().any(|msg| !msg.attachments.is_empty()) {
        return Ok(data);
    }
    if crate::api::load_box(host, &payload.session_id)
        .await?
        .is_none()
    {
        return Ok(data);
    }
    let key = format!("{VISION_KEY_PREFIX}{}", payload.session_id);
    let supports_vision = store::get::<H, bool>(host, NAMESPACE, &key)
        .await
        .ok()
        .flatten()
        .unwrap_or(true);
    for msg in &mut payload.messages {
        let attachments = std::mem::take(&mut msg.attachments);
        if attachments.is_empty() {
            continue;
        }
        let (suffix, images) = resolve_items(
            host,
            &payload.session_id,
            attachments,
            supports_vision,
            msg.images.len(),
        )
        .await;
        msg.content = append_attachment_suffix(&msg.content, &suffix);
        msg.images.extend(images);
    }
    encode(&payload)
}

async fn resolve_items<H: Host>(
    host: &H,
    session_id: &str,
    attachments: Vec<AttachmentRef>,
    supports_vision: bool,
    existing_images: usize,
) -> (String, Vec<ImageAttachment>) {
    let mut items = Vec::with_capacity(attachments.len());
    let mut planned_images = existing_images;
    for attachment in attachments {
        let resolved = resolve_one(host, session_id, &attachment.id).await;
        let bytes = match &resolved {
            Some(res) if needs_inline_image_bytes(res, supports_vision, planned_images) => {
                let loaded = read_one(host, &attachment.id).await;
                if loaded.as_ref().is_some_and(|b| {
                    b.size_bytes > 0
                        && b.size_bytes <= MAX_INLINE_IMAGE_BYTES
                        && !b.bytes_base64.is_empty()
                }) {
                    planned_images += 1;
                }
                loaded
            }
            _ => None,
        };
        items.push(ResolvedAttachmentInput {
            attachment,
            resolved,
            bytes,
        });
    }
    resolve_turn_attachments(&items, supports_vision, existing_images)
}

async fn resolve_one<H: Host>(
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

async fn read_one<H: Host>(host: &H, id: &str) -> Option<ReadBytesRes> {
    let req = ReadBytesReq {
        id: id.to_owned(),
        max_bytes: MAX_INLINE_IMAGE_BYTES,
    };
    call_json(host, services::FILE_STORE, "read_bytes", &req)
        .await
        .ok()
}
