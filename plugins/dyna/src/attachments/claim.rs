use dyna_room::types::{AttachmentRef, Principal, Surface};
use nacho_contracts::file_store::{AttachmentMeta, GetMetaReq, MAX_FILE_BYTES};
use nacho_contracts::services;

use crate::host::{Host, call_json};
use crate::models::FeedEntry;

fn eligible_refs(entry: &FeedEntry) -> &[AttachmentRef] {
    match (&entry.from, entry.surface) {
        (Principal::Owner, Surface::Feed | Surface::Dm) | (Principal::Engine, Surface::Engine) => {
            if entry.attachments.is_empty() {
                &entry.post.attachments
            } else {
                &entry.attachments
            }
        }
        (Principal::Session { .. }, Surface::Feed) if entry.host_exported_paths => {
            &entry.attachments
        }
        _ => &[],
    }
}

pub(crate) async fn claimed_refs<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    viewer: &str,
    entry: &FeedEntry,
) -> Vec<AttachmentRef> {
    if !entry
        .deliveries
        .iter()
        .any(|d| d.to.session_id() == Some(viewer))
    {
        return Vec::new();
    }
    let mut refs = Vec::new();
    for item in eligible_refs(entry) {
        if let Some(file) = canonical_ref(host, room_id, &item.id).await {
            refs.push(file);
        }
    }
    refs
}

async fn canonical_ref<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    id: &str,
) -> Option<AttachmentRef> {
    if id.trim().is_empty() {
        return None;
    }
    let req = GetMetaReq { id: id.to_owned() };
    let meta: AttachmentMeta = call_json(host, services::FILE_STORE, "get_meta", &req)
        .await
        .ok()?;
    if meta.id != id
        || meta.scope_id != room_id
        || meta.size_bytes > MAX_FILE_BYTES
        || meta.name.trim().is_empty()
        || meta.name.contains(['/', '\\'])
        || meta.name.chars().any(char::is_control)
        || matches!(meta.name.as_str(), "." | "..")
        || meta.mime_type.trim().is_empty()
        || meta.mime_type.chars().any(char::is_control)
    {
        return None;
    }
    Some(AttachmentRef {
        id: meta.id,
        name: meta.name,
        mime_type: meta.mime_type,
        size_bytes: meta.size_bytes,
    })
}
