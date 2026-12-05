use std::collections::BTreeMap;
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::file_store::AttachmentRef;
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::attachments::resolve_attachments;
use crate::host::{Host, HostError, HostFuture};

#[derive(Default)]
struct StubFileHost {
    resolved: BTreeMap<String, Value>,
    bytes: BTreeMap<String, Value>,
    read_calls: Mutex<Vec<String>>,
}

impl Host for StubFileHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let id = input
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let res = match (service, method) {
            (services::FILE_STORE, "resolve_for_session") => self
                .resolved
                .get(&id)
                .cloned()
                .ok_or_else(|| HostError::new("not_found", "missing")),
            (services::FILE_STORE, "read_bytes") => {
                self.read_calls.lock().unwrap().push(id.clone());
                self.bytes
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| HostError::new("not_found", "missing"))
            }
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        };
        Box::pin(async move { res })
    }

    fn emit<'a>(
        &'a self,
        _topic: &'a str,
        _data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async { Ok(Value::Null) })
    }
}

fn make_att(id: &str, name: &str, mime: &str, size_bytes: u64) -> AttachmentRef {
    AttachmentRef {
        id: id.to_owned(),
        name: name.to_owned(),
        mime_type: mime.to_owned(),
        size_bytes,
    }
}

#[tokio::test]
async fn resolves_inline_images_paths_and_unreadable_entries() {
    let mut host = StubFileHost::default();
    host.resolved.insert(
        "att_img".to_owned(),
        json!({
            "session_path": "/box/shared/attachments/att_img/shot.png",
            "host_path": "/srv/shot.png",
            "name": "shot.png",
            "mime_type": "image/png",
            "size_bytes": 4
        }),
    );
    host.bytes.insert(
        "att_img".to_owned(),
        json!({ "bytes_base64": STANDARD.encode(b"png!"), "size_bytes": 4 }),
    );
    host.resolved.insert(
        "att_doc".to_owned(),
        json!({
            "session_path": "/box/shared/attachments/att_doc/notes.md",
            "host_path": "/srv/notes.md",
            "name": "notes.md",
            "mime_type": "text/markdown",
            "size_bytes": 1500
        }),
    );

    let refs = vec![
        make_att("att_img", "shot.png", "image/png", 4),
        make_att("att_doc", "notes.md", "text/markdown", 1500),
        make_att("att_gone", "missing.pdf", "application/pdf", 512),
    ];

    let (suffix, images) = resolve_attachments(&host, "sess_1", refs.clone(), true, 0).await;
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].id, "att_img");
    assert_eq!(images[0].data_base64, STANDARD.encode(b"png!"));
    assert_eq!(
        suffix,
        "[Attachments: /box/shared/attachments/att_doc/notes.md (2 KB, text/markdown), missing.pdf (512 B, application/pdf, not readable here)]"
    );

    let (no_vis_suffix, no_vis_images) = resolve_attachments(&host, "sess_1", refs, false, 0).await;
    assert!(no_vis_images.is_empty());
    assert!(no_vis_suffix.contains("/box/shared/attachments/att_img/shot.png"));
}

#[tokio::test]
async fn inlines_images_without_session_path_and_falls_back_cleanly() {
    let mut host = StubFileHost::default();
    host.resolved.insert(
        "att_none_path".to_owned(),
        json!({
            "session_path": null,
            "host_path": "/srv/remote.png",
            "name": "remote.png",
            "mime_type": "image/png; charset=binary",
            "size_bytes": 4
        }),
    );
    host.bytes.insert(
        "att_none_path".to_owned(),
        json!({ "bytes_base64": STANDARD.encode(b"png!"), "size_bytes": 4 }),
    );
    host.resolved.insert(
        "att_blank_path".to_owned(),
        json!({
            "session_path": "   ",
            "host_path": "/srv/blank.jpg",
            "name": "blank.jpg",
            "mime_type": "image/jpeg",
            "size_bytes": 4
        }),
    );
    host.bytes.insert(
        "att_blank_path".to_owned(),
        json!({ "bytes_base64": STANDARD.encode(b"jpg!"), "size_bytes": 4 }),
    );
    host.resolved.insert(
        "att_doc_no_path".to_owned(),
        json!({
            "session_path": null,
            "host_path": "/srv/spec.md",
            "name": "spec.md",
            "mime_type": "text/markdown",
            "size_bytes": 1500
        }),
    );
    host.resolved.insert(
        "att_huge_no_path".to_owned(),
        json!({
            "session_path": null,
            "host_path": "/srv/huge.png",
            "name": "huge.png",
            "mime_type": "image/png",
            "size_bytes": 11 * 1024 * 1024
        }),
    );
    host.bytes.insert(
        "att_huge_no_path".to_owned(),
        json!({ "bytes_base64": STANDARD.encode(b"huge"), "size_bytes": 11 * 1024 * 1024 }),
    );
    host.bytes.insert(
        "att_unresolved".to_owned(),
        json!({ "bytes_base64": STANDARD.encode(b"nope"), "size_bytes": 4 }),
    );

    let refs = vec![
        make_att("att_none_path", "remote.png", "image/png", 4),
        make_att("att_blank_path", "blank.jpg", "image/jpeg", 4),
        make_att("att_doc_no_path", "spec.md", "text/markdown", 1500),
        make_att("att_huge_no_path", "huge.png", "image/png", 11 * 1024 * 1024),
        make_att("att_unresolved", "denied.png", "image/png", 4),
    ];

    let (suffix, images) = resolve_attachments(&host, "sess_1", refs, true, 0).await;
    assert_eq!(images.len(), 2);
    assert_eq!(images[0].id, "att_none_path");
    assert_eq!(images[0].name, "remote.png");
    assert_eq!(images[0].mime_type, "image/png");
    assert_eq!(images[0].size_bytes, 4);
    assert_eq!(images[0].data_base64, STANDARD.encode(b"png!"));
    assert_eq!(images[1].id, "att_blank_path");
    assert_eq!(images[1].mime_type, "image/jpeg");
    assert_eq!(images[1].data_base64, STANDARD.encode(b"jpg!"));
    assert_eq!(
        suffix,
        "[Attachments: spec.md (2 KB, text/markdown, not readable here), huge.png (11.0 MB, image/png, not readable here), denied.png (4 B, image/png, not readable here)]"
    );
    assert_eq!(
        *host.read_calls.lock().unwrap(),
        vec!["att_none_path", "att_blank_path"]
    );

    let single = vec![make_att("att_none_path", "remote.png", "image/png", 4)];
    let (no_vis_suffix, no_vis_images) =
        resolve_attachments(&host, "sess_1", single.clone(), false, 0).await;
    assert!(no_vis_images.is_empty());
    assert_eq!(
        no_vis_suffix,
        "[Attachments: remote.png (4 B, image/png, not readable here)]"
    );

    let (capped_suffix, capped_images) =
        resolve_attachments(&host, "sess_1", single, true, 10).await;
    assert!(capped_images.is_empty());
    assert_eq!(
        capped_suffix,
        "[Attachments: remote.png (4 B, image/png, not readable here)]"
    );
}
