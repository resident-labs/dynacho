#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use nacho_contracts::file_store::{
    AttachmentMeta, AttachmentRef, MAX_FILE_BYTES, ResolveForSessionRes, ResolveLocalRes,
};
use crate::types::DeleteFileRes;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{CONFIG_KEY, CONFIG_NS, TOPIC_STAGE_FROM_SESSION};
use crate::types::FileStoreSharedFsConfig;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dynacho-fs-store-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    runtimes: Mutex<BTreeMap<String, String>>,
    box_calls: Mutex<Vec<Value>>,
    box_copy_source: Mutex<Option<(PathBuf, Vec<u8>)>>,
}

impl FakeHost {
    fn configured(server_root: &Path, staging_dir: Option<&Path>) -> Self {
        let host = Self::default();
        let cfg = FileStoreSharedFsConfig {
            server_root: Some(server_root.to_string_lossy().into_owned()),
            staging_dir: staging_dir.map(|p| p.to_string_lossy().into_owned()),
        };
        host.kv.lock().unwrap().insert(
            (CONFIG_NS.to_owned(), CONFIG_KEY.to_owned()),
            serde_json::to_value(cfg).unwrap(),
        );
        host
    }

    fn set_runtime(&self, session_id: &str, runtime_id: &str) {
        self.runtimes
            .lock()
            .unwrap()
            .insert(session_id.to_owned(), runtime_id.to_owned());
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => {
                let req: KvGetReq = decode(input)?;
                let value = self.kv.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                encode(&KvGetRes { value })
            }
            (services::STORAGE, "kv_put") => {
                let req: KvPutReq = decode(input)?;
                self.kv
                    .lock()
                    .unwrap()
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_delete") => {
                let req: KvDeleteReq = decode(input)?;
                self.kv.lock().unwrap().remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            (services::RUNTIMES, "get_thread_runtime") => {
                let sid = input["session_id"].as_str().unwrap_or_default();
                let runtime_id = self
                    .runtimes
                    .lock()
                    .unwrap()
                    .get(sid)
                    .cloned()
                    .unwrap_or_else(|| "local".to_owned());
                Ok(json!({ "session_id": sid, "runtime_id": runtime_id }))
            }
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        }
    }

    fn handle_stage_event(&self, input: Value) -> Result<Value, HostError> {
        self.box_calls.lock().unwrap().push(input.clone());
        let dst_path = input["dst_path"].as_str().unwrap_or_default();
        if let Some((shared_root, content)) = self.box_copy_source.lock().unwrap().clone()
            && let Some(rel) = dst_path.strip_prefix("/box/shared/")
        {
            let dest = shared_root.join(rel);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(&dest, content).unwrap();
        }
        Ok(json!({ "handled": true }))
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let res = if topic == TOPIC_STAGE_FROM_SESSION {
            self.handle_stage_event(data)
        } else {
            Ok(data)
        };
        Box::pin(async move { res })
    }
}

#[tokio::test]
async fn put_round_trip_and_delete_owned_file() {
    let dir = TempDir::new("put");
    let host = FakeHost::configured(dir.path(), None);
    let data = b"hello attachment";
    let put_res: AttachmentRef = decode(
        api::dispatch(
            &host,
            "put",
            json!({
                "scope_id": "room_1",
                "name": "../notes/hello.txt",
                "mime_type": "text/plain",
                "bytes_base64": STANDARD.encode(data)
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(put_res.id.starts_with("att_"));
    assert_eq!(put_res.id.len(), 36);
    assert_eq!(put_res.name, "hello.txt");
    assert_eq!(put_res.size_bytes, data.len() as u64);

    let meta: AttachmentMeta = decode(
        api::dispatch(&host, "get_meta", json!({ "id": put_res.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(meta.scope_id, "room_1");

    let local: ResolveLocalRes = decode(
        api::dispatch(&host, "resolve_local", json!({ "id": put_res.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(fs::read(&local.host_path).unwrap(), data);

    let del: DeleteFileRes = decode(
        api::dispatch(&host, "delete", json!({ "id": put_res.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(del.deleted);
    assert!(!Path::new(&local.host_path).exists());
}

#[tokio::test]
async fn put_from_staged_file_and_rejects_escape() {
    let dir = TempDir::new("staged");
    let staging = dir.path().join("staging");
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join("upload_1.bin"), b"staged-bytes").unwrap();
    let host = FakeHost::configured(&dir.path().join("root"), Some(&staging));

    let err = api::dispatch(
        &host,
        "put",
        json!({
            "scope_id": "room_1",
            "name": "bad.bin",
            "mime_type": "application/octet-stream",
            "staged_name": "../upload_1.bin"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "invalid_input");

    let res: AttachmentRef = decode(
        api::dispatch(
            &host,
            "put",
            json!({
                "scope_id": "room_1",
                "name": "doc.md",
                "mime_type": "",
                "staged_name": "upload_1.bin"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.mime_type, "text/markdown");
    assert_eq!(res.size_bytes, 12);
    assert!(!staging.join("upload_1.bin").exists());
}

#[tokio::test]
async fn import_shared_path_is_zero_copy_and_delete_preserves_user_file() {
    let dir = TempDir::new("zerocopy");
    let shared_dir = dir.path().join("room_a").join("shared");
    fs::create_dir_all(shared_dir.join("reports")).unwrap();
    let user_file = shared_dir.join("reports").join("summary.md");
    fs::write(&user_file, b"# summary").unwrap();

    let host = FakeHost::configured(dir.path(), None);
    let att: AttachmentRef = decode(
        api::dispatch(
            &host,
            "import_path",
            json!({
                "session_id": "sess_1",
                "scope_id": "room_a",
                "path": "/box/shared/reports/summary.md"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(att.name, "summary.md");
    assert_eq!(att.mime_type, "text/markdown");
    assert!(!shared_dir.join("attachments").exists());

    let local: ResolveLocalRes = decode(
        api::dispatch(&host, "resolve_local", json!({ "id": att.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(PathBuf::from(&local.host_path), fs::canonicalize(&user_file).unwrap());

    let del: DeleteFileRes = decode(
        api::dispatch(&host, "delete", json!({ "id": att.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(del.deleted);
    assert!(user_file.exists());
}

#[tokio::test]
async fn import_private_box_path_stages_via_podman_and_resolves_for_session() {
    let dir = TempDir::new("boxstage");
    let shared_dir = dir.path().join("room_b").join("shared");
    fs::create_dir_all(&shared_dir).unwrap();

    let host = FakeHost::configured(dir.path(), None);
    host.set_runtime("sess_box", "podman");
    host.set_runtime("sess_local", "local");
    *host.box_copy_source.lock().unwrap() = Some((shared_dir, b"png-data".to_vec()));

    let att: AttachmentRef = decode(
        api::dispatch(
            &host,
            "import_path",
            json!({ "session_id": "sess_box", "scope_id": "room_b", "path": "/box/work/plot.png" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(att.name, "plot.png");
    assert_eq!(att.mime_type, "image/png");
    assert_eq!(att.size_bytes, 8);
    assert_eq!(host.box_calls.lock().unwrap().len(), 1);
    assert_eq!(host.box_calls.lock().unwrap()[0]["src_path"], "/box/work/plot.png");

    let boxed: ResolveForSessionRes = decode(
        api::dispatch(&host, "resolve_for_session", json!({ "id": att.id, "session_id": "sess_box" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        boxed.session_path.as_deref(),
        Some(format!("/box/shared/attachments/{}/plot.png", att.id).as_str())
    );

    let local: ResolveForSessionRes = decode(
        api::dispatch(&host, "resolve_for_session", json!({ "id": att.id, "session_id": "sess_local" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let resolved_local: ResolveLocalRes = decode(
        api::dispatch(&host, "resolve_local", json!({ "id": att.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(local.session_path.as_deref(), Some(resolved_local.host_path.as_str()));
}

#[tokio::test]
async fn confinement_rejects_traversal_and_escaping_symlinks() {
    let dir = TempDir::new("confine");
    let shared_dir = dir.path().join("room_c").join("shared");
    fs::create_dir_all(&shared_dir).unwrap();
    let outside = dir.path().join("secret.txt");
    fs::write(&outside, b"top-secret").unwrap();
    symlink(&outside, shared_dir.join("link.txt")).unwrap();
    symlink(dir.path(), shared_dir.join("escape_dir")).unwrap();

    let host = FakeHost::configured(dir.path(), None);

    for bad_path in [
        "/box/shared/../secret.txt",
        "/box/shared/link.txt",
        "/box/shared/escape_dir/secret.txt",
    ] {
        let err = api::dispatch(
            &host,
            "import_path",
            json!({
                "session_id": "s1",
                "scope_id": "room_c",
                "path": bad_path
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_path", "path {bad_path} should fail");
    }

    let bad_scope = api::dispatch(
        &host,
        "put",
        json!({
            "scope_id": "../escape",
            "name": "a.txt",
            "mime_type": "text/plain",
            "bytes_base64": STANDARD.encode(b"x")
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(bad_scope.code, "invalid_input");
}

#[tokio::test]
async fn enforces_50_mib_size_cap() {
    let dir = TempDir::new("cap");
    let shared_dir = dir.path().join("room_d").join("shared");
    fs::create_dir_all(&shared_dir).unwrap();
    let big = shared_dir.join("huge.bin");
    let file = File::create(&big).unwrap();
    file.set_len(MAX_FILE_BYTES + 1).unwrap();

    let host = FakeHost::configured(dir.path(), None);
    let err = api::dispatch(
        &host,
        "import_path",
        json!({
            "session_id": "s1",
            "scope_id": "room_d",
            "path": "/box/shared/huge.bin"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "payload_too_large");
}

#[tokio::test]
async fn read_bytes_returns_base64_and_enforces_limit_and_missing() {
    let dir = TempDir::new("readbytes");
    let host = FakeHost::configured(dir.path(), None);
    let att: AttachmentRef = decode(
        api::dispatch(
            &host,
            "put",
            json!({
                "scope_id": "room_e",
                "name": "sample.png",
                "mime_type": "image/png",
                "bytes_base64": STANDARD.encode(b"0123456789")
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    let ok: nacho_contracts::file_store::ReadBytesRes = decode(
        api::dispatch(
            &host,
            "read_bytes",
            json!({ "id": att.id, "max_bytes": 10 }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ok.size_bytes, 10);
    assert_eq!(STANDARD.decode(&ok.bytes_base64).unwrap(), b"0123456789");

    let too_big = api::dispatch(
        &host,
        "read_bytes",
        json!({ "id": att.id, "max_bytes": 9 }),
    )
    .await
    .unwrap_err();
    assert_eq!(too_big.code, "payload_too_large");

    let missing = api::dispatch(
        &host,
        "read_bytes",
        json!({ "id": "att_missing", "max_bytes": 1024 }),
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code, "not_found");
}
