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
    resolve_calls: Mutex<Vec<(String, String)>>,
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
            (services::FILE_STORE, "resolve_for_session") => {
                let session_id = input
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                self.resolve_calls
                    .lock()
                    .unwrap()
                    .push((session_id, id.clone()));
                self.resolved
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| HostError::new("not_found", "missing"))
            }
            (services::FILE_STORE, "get_meta") => self
                .resolved
                .get(&id)
                .cloned()
                .map(|mut meta| {
                    meta["id"] = json!(id);
                    meta["scope_id"] = json!("room");
                    meta["created_at_ms"] = json!(0);
                    meta
                })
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
    assert_eq!(images[0].mime_type, "image/png");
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
        "att_img".to_owned(),
        json!({
            "session_path": null,
            "name": "remote.png",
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
            "session_path": null,
            "name": "spec.md",
            "mime_type": "text/markdown",
            "size_bytes": 1500
        }),
    );
    host.bytes.insert(
        "att_denied".to_owned(),
        json!({ "bytes_base64": STANDARD.encode(b"nope"), "size_bytes": 4 }),
    );

    let refs = vec![
        make_att("att_img", "not-a-photo.txt", "text/plain", 4000),
        make_att("att_doc", "spec.md", "text/markdown", 1500),
        make_att("att_denied", "denied.png", "image/png", 4),
    ];

    let (suffix, images) = resolve_attachments(&host, "sess_steer", refs.clone(), true, 0).await;
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].id, "att_img");
    assert_eq!(images[0].mime_type, "image/png");
    assert_eq!(images[0].data_base64, STANDARD.encode(b"png!"));
    assert_eq!(
        suffix,
        "[Attachments: spec.md (2 KB, text/markdown, not readable here), denied.png (4 B, image/png, not readable here)]"
    );
    assert_eq!(
        *host.resolve_calls.lock().unwrap(),
        vec![
            ("sess_steer".to_owned(), "att_doc".to_owned()),
            ("sess_steer".to_owned(), "att_denied".to_owned()),
        ]
    );
    assert_eq!(*host.read_calls.lock().unwrap(), vec!["att_img"]);
    assert_eq!(images[0].name, "remote.png");
    host.resolve_calls.lock().unwrap().clear();
    host.resolved.get_mut("att_doc").unwrap()["session_path"] =
        json!(".attachments/att_doc/spec.md");
    verify_direct_steer(&host, refs).await;
}

async fn verify_direct_steer(host: &StubFileHost, refs: Vec<AttachmentRef>) {
    use super::{FakeAcpLog, FakeHost, FakeVendor, seed_account, test_state};
    use std::sync::{Arc, atomic::Ordering};

    let boot = FakeHost::new();
    seed_account(&boot, "account", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state(
        "attach-steer",
        vec![FakeVendor::arc("fake-agy", true)],
        log.clone(),
    );
    let turn = json!({"session_id":"sess_steer","turn_id":1,"prompt":"hi","model_config":{"provider":"fake-agy","model":"m"}});
    crate::api::dispatch(&state, &boot, "run_external_turn", turn)
        .await
        .unwrap();
    let session = state.supervisor.get("sess_steer").unwrap();
    session.supports_vision.store(true, Ordering::SeqCst);
    let _guard = session.enter_prompt();
    let req = json!({"session_id":"sess_steer","content":"files","attachments":refs});
    assert_eq!(
        crate::api::dispatch(&state, host, "steer", req)
            .await
            .unwrap()["queued"],
        1
    );
    let calls = log.params_for("session/prompt");
    assert_eq!(calls[1]["prompt"][1]["type"], "image");
    assert!(
        calls[1]["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .contains(".attachments/att_doc/spec.md")
    );
    assert!(
        !host
            .resolve_calls
            .lock()
            .unwrap()
            .iter()
            .any(|(_, id)| id == "att_img")
    );
}
