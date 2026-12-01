use dyna_room::types::AttachmentRef;
use nacho_contracts::llm::ImageAttachment;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, call_json};
use crate::manifest::ATTACHMENTS_SERVICE;
use crate::models::FeedEntry;

#[derive(Serialize)]
struct AttachFromSessionReq<'a> {
    session_id: &'a str,
    scope_id: &'a str,
    path: &'a str,
}

#[derive(Serialize)]
struct PrepareTurnReq<'a> {
    session_id: &'a str,
    attachments: &'a [AttachmentRef],
    supports_vision: bool,
}

#[derive(Deserialize)]
struct PrepareTurnRes {
    #[serde(default)]
    prompt_suffix: String,
    #[serde(default)]
    images: Vec<ImageAttachment>,
}

pub(crate) fn entry_attachments(entry: &FeedEntry) -> &[AttachmentRef] {
    if !entry.attachments.is_empty() {
        &entry.attachments
    } else {
        &entry.post.attachments
    }
}

pub(crate) async fn attach_paths<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    paths: &[String],
) -> Result<Vec<AttachmentRef>, HostError> {
    let mut attached = Vec::with_capacity(paths.len());
    for raw in paths {
        let path = raw.trim();
        if path.is_empty() {
            return Err(HostError::new("invalid_argument", "path cannot be empty"));
        }
        let req = AttachFromSessionReq {
            session_id,
            scope_id: room_id,
            path,
        };
        let item: AttachmentRef =
            call_json(host, ATTACHMENTS_SERVICE, "attach_from_session", &req).await?;
        attached.push(item);
    }
    Ok(attached)
}

pub(crate) async fn prepare_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    attachments: &[AttachmentRef],
    supports_vision: bool,
) -> (String, Vec<ImageAttachment>) {
    if attachments.is_empty() {
        return (String::new(), Vec::new());
    }
    let req = PrepareTurnReq {
        session_id,
        attachments,
        supports_vision,
    };
    match call_json::<_, _, PrepareTurnRes>(host, ATTACHMENTS_SERVICE, "prepare_turn", &req).await {
        Ok(res) => (res.prompt_suffix, res.images),
        Err(_) => (String::new(), Vec::new()),
    }
}

pub(crate) fn append_prompt_suffix(prompt: String, suffix: &str) -> String {
    let suffix = suffix.trim();
    if suffix.is_empty() {
        return prompt;
    }
    if prompt.trim().is_empty() {
        return suffix.to_owned();
    }
    format!("{prompt}\n\n{suffix}")
}
