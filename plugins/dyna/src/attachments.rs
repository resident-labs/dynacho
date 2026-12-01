use dyna_room::types::AttachmentRef;
use nacho_contracts::services;
use serde::Serialize;

use crate::host::{Host, HostError, call_json};
use crate::models::FeedEntry;

#[derive(Debug, Serialize)]
struct ImportPathReq {
    session_id: String,
    scope_id: String,
    path: String,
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
        let req = ImportPathReq {
            session_id: session_id.to_owned(),
            scope_id: room_id.to_owned(),
            path: path.to_owned(),
        };
        let item: AttachmentRef = call_json(host, services::FILE_STORE, "import_path", &req).await?;
        attached.push(item);
    }
    Ok(attached)
}
