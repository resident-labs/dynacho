#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use nacho_contracts::file_store::{
    AttachmentRef, ImportPathReq, ResolveForSessionReq, ResolveForSessionRes,
};
use nacho_contracts::services::FILE_STORE as SERVICE_FILE_STORE;
use crate::api;
use crate::contract::{
    MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES, PrepareTurnRes, SERVICE_ATTACHMENTS,
};
use crate::host::{Host, HostError, HostFuture, decode, encode};

#[derive(Default)]
struct FakeHost {
    resolved: Mutex<BTreeMap<String, ResolveForSessionRes>>,
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    imports: Mutex<Vec<ImportPathReq>>,
}

impl FakeHost {
    fn add_file(&self, id: &str, res: ResolveForSessionRes, bytes: Vec<u8>) {
        self.files
            .lock()
            .unwrap()
            .insert(res.host_path.clone(), bytes);
        self.resolved.lock().unwrap().insert(id.to_owned(), res);
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (SERVICE_FILE_STORE, "import_path") => {
                let req: ImportPathReq = decode(input)?;
                let name = req
                    .path
                    .rsplit('/')
                    .next()
                    .unwrap_or("file")
                    .to_owned();
                self.imports.lock().unwrap().push(req);
                encode(&AttachmentRef {
                    id: "att_0123456789abcdef0123456789abcdef".to_owned(),
                    name,
                    mime_type: "text/markdown".to_owned(),
                    size_bytes: 2048,
                })
            }
            (SERVICE_FILE_STORE, "resolve_for_session") => {
                let req: ResolveForSessionReq = decode(input)?;
                let res = self
                    .resolved
                    .lock()
                    .unwrap()
                    .get(&req.id)
                    .cloned()
                    .ok_or_else(|| HostError::new("not_found", "missing"))?;
                encode(&res)
            }
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        }
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }

    fn read_file_bounded(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
        let data = self.files.lock().unwrap().get(path)?.clone();
        ((data.len() as u64) <= max_bytes).then_some(data)
    }
}

#[tokio::test]
async fn attach_from_session_delegates_to_file_store() {
    let host = FakeHost::default();
    let res: AttachmentRef = decode(
        api::dispatch(
            &host,
            SERVICE_ATTACHMENTS,
            "attach_from_session",
            json!({
                "session_id": "s1",
                "scope_id": "scope_1",
                "path": "/tmp/spec.md"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.name, "spec.md");
    assert_eq!(host.imports.lock().unwrap().len(), 1);
}

fn sample_ref(id: &str, name: &str, mime_type: &str, size_bytes: u64) -> AttachmentRef {
    AttachmentRef {
        id: id.to_owned(),
        name: name.to_owned(),
        mime_type: mime_type.to_owned(),
        size_bytes,
    }
}

fn seed_vision_fixture(host: &FakeHost) -> Vec<AttachmentRef> {
    host.add_file(
        "att_img",
        ResolveForSessionRes {
            session_path: "/box/shared/attachments/att_img/chart.png".to_owned(),
            host_path: "/host/chart.png".to_owned(),
            name: "chart.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: 4,
        },
        vec![1, 2, 3, 4],
    );
    host.add_file(
        "att_doc",
        ResolveForSessionRes {
            session_path: "/box/shared/attachments/att_doc/spec.md".to_owned(),
            host_path: "/host/spec.md".to_owned(),
            name: "spec.md".to_owned(),
            mime_type: "text/markdown".to_owned(),
            size_bytes: 12 * 1024,
        },
        b"# spec".to_vec(),
    );
    vec![
        sample_ref("att_img", "chart.png", "image/png", 4),
        sample_ref("att_doc", "spec.md", "text/markdown", 12 * 1024),
    ]
}

#[tokio::test]
async fn prepare_turn_builds_suffix_and_inlines_images_only_for_vision() {
    let host = FakeHost::default();
    let atts = seed_vision_fixture(&host);
    let vision: PrepareTurnRes = decode(
        api::dispatch(
            &host,
            SERVICE_ATTACHMENTS,
            "prepare_turn",
            json!({ "session_id": "s1", "attachments": atts, "supports_vision": true }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        vision.prompt_suffix,
        "[Attachments: /box/shared/attachments/att_img/chart.png (4 B, image/png), /box/shared/attachments/att_doc/spec.md (12 KB, text/markdown)]"
    );
    assert_eq!(vision.images.len(), 1);
    assert_eq!(vision.images[0].data_base64, STANDARD.encode([1, 2, 3, 4]));

    let text_only: PrepareTurnRes = decode(
        api::dispatch(
            &host,
            SERVICE_ATTACHMENTS,
            "prepare_turn",
            json!({ "session_id": "s1", "attachments": atts, "supports_vision": false }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(text_only.images.is_empty());
    assert_eq!(text_only.prompt_suffix, vision.prompt_suffix);
}

#[tokio::test]
async fn prepare_turn_enforces_10_mib_and_10_image_inline_caps() {
    let host = FakeHost::default();
    let mut atts = vec![sample_ref("att_huge", "huge.png", "image/png", MAX_INLINE_IMAGE_BYTES + 1)];
    host.add_file(
        "att_huge",
        ResolveForSessionRes {
            session_path: "/local/huge.png".to_owned(),
            host_path: "/local/huge.png".to_owned(),
            name: "huge.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: MAX_INLINE_IMAGE_BYTES + 1,
        },
        vec![0],
    );
    for idx in 0..12 {
        let id = format!("att_{idx}");
        let name = format!("img_{idx}.webp");
        host.add_file(
            &id,
            ResolveForSessionRes {
                session_path: format!("/local/{name}"),
                host_path: format!("/local/{name}"),
                name: name.clone(),
                mime_type: "image/webp".to_owned(),
                size_bytes: 3,
            },
            vec![9, 8, 7],
        );
        atts.push(sample_ref(&id, &name, "image/webp", 3));
    }

    let res: PrepareTurnRes = decode(
        api::dispatch(
            &host,
            SERVICE_ATTACHMENTS,
            "prepare_turn",
            json!({ "session_id": "s1", "attachments": atts, "supports_vision": true }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.images.len(), MAX_INLINE_IMAGES);
    assert!(res.prompt_suffix.contains("/local/huge.png"));
    assert!(res.prompt_suffix.contains("/local/img_11.webp"));
    assert!(!res.images.iter().any(|img| img.id == "att_huge"));
}
