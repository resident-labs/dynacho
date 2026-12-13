mod claim;
mod delivery;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_room::types::AttachmentRef;
use nacho_contracts::compute::{ComputePin, ComputeState, ComputeStatus, ComputeTier, SessionComputeRes};
use nacho_contracts::file_store::{DeleteFileReq, PutFileReq};

use super::*;
use crate::attachments::{
    ComputeExportError, ComputeExportTransfer, ExportFuture, ExportWorkspaceFileReq,
    ExportWorkspaceFileRes, MAX_BATCH_ENCODED_BYTES, MAX_BATCH_RAW_BYTES, MAX_FILE_RAW_BYTES,
    MAX_PATH_BYTES, MAX_PATHS_PER_POST, WorkspaceRelPath, detect_mime_type,
};

#[derive(Default)]
struct FakeExportTransfer {
    calls: Mutex<Vec<ExportWorkspaceFileReq>>,
    replies: Mutex<VecDeque<Result<ExportWorkspaceFileRes, ComputeExportError>>>,
    barrier: Mutex<Option<Arc<Barrier>>>,
}

impl FakeExportTransfer {
    fn queue_file(&self, bytes: &[u8], generation: &str, workspace_id: &str) {
        self.replies.lock().unwrap().push_back(Ok(ExportWorkspaceFileRes {
            bytes_base64: STANDARD.encode(bytes),
            size_bytes: bytes.len(),
            generation: generation.to_owned(),
            workspace_id: workspace_id.to_owned(),
        }));
    }
}

impl ComputeExportTransfer for FakeExportTransfer {
    fn export_workspace_file<'a>(&'a self, req: ExportWorkspaceFileReq) -> ExportFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(req);
            let barrier = self.barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                let released = barrier.release.notified();
                barrier.entered.notify_one();
                released.await;
            }
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ComputeExportError::new("no_reply", "no queued export reply"))?
        })
    }
}

struct AttachmentHost {
    inner: FakeHost,
    pin: Mutex<Option<ComputePin>>,
    compute_absent: Mutex<bool>,
    compute_state: Mutex<ComputeState>,
    ensure_calls: AtomicUsize,
    fs_local_calls: AtomicUsize,
    projects_calls: AtomicUsize,
    puts: Mutex<Vec<PutFileReq>>,
    stored_bytes: Mutex<BTreeMap<String, Vec<u8>>>,
    metadata: Mutex<BTreeMap<String, Value>>,
    lookups: Mutex<Vec<String>>,
    reads: Mutex<Vec<(String, u64)>>,
    compute_calls: AtomicUsize,
    deleted_ids: Mutex<Vec<String>>,
    next_file_id: AtomicUsize,
    fail_log_append: Mutex<bool>,
    fail_client_post_put: Mutex<bool>,
    fail_runtime_save: Mutex<bool>,
}

impl Default for AttachmentHost {
    fn default() -> Self {
        Self {
            inner: FakeHost::default(),
            pin: Mutex::new(Some(ComputePin {
                session_id: String::new(),
                provider_id: "cf-container".to_owned(),
                service: "service.compute.cf".to_owned(),
                tier: ComputeTier::Container,
                generation: Some("gen-1".to_owned()),
            })),
            compute_absent: Mutex::new(false),
            compute_state: Mutex::new(ComputeState::Awake),
            ensure_calls: AtomicUsize::new(0),
            fs_local_calls: AtomicUsize::new(0),
            projects_calls: AtomicUsize::new(0),
            puts: Mutex::new(Vec::new()),
            stored_bytes: Mutex::new(BTreeMap::new()),
            metadata: Mutex::default(),
            lookups: Mutex::default(),
            reads: Mutex::default(),
            compute_calls: AtomicUsize::default(),
            deleted_ids: Mutex::new(Vec::new()),
            next_file_id: AtomicUsize::new(1),
            fail_log_append: Mutex::new(false),
            fail_client_post_put: Mutex::new(false),
            fail_runtime_save: Mutex::default(),
        }
    }
}

impl AttachmentHost {
    fn handle_compute(&self, method: &str, input: Value) -> Result<Value, HostError> {
        self.compute_calls.fetch_add(1, Ordering::SeqCst);
        if *self.compute_absent.lock().unwrap() {
            return Err(HostError::new("service_not_found", "service.compute not mounted"));
        }
        match method {
            "get_session_compute" => {
                let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
                let pin = self.pin.lock().unwrap().clone().map(|mut p| {
                    p.session_id = sid.clone();
                    p
                });
                encode(&SessionComputeRes {
                    session_id: sid,
                    override_provider_id: None,
                    pin,
                })
            }
            "status" => {
                let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
                encode(&ComputeStatus {
                    session_id: sid,
                    runtime_id: "cf-container".to_owned(),
                    state: *self.compute_state.lock().unwrap(),
                    ..ComputeStatus::default()
                })
            }
            "ensure" => {
                self.ensure_calls.fetch_add(1, Ordering::SeqCst);
                Err(HostError::new("unexpected_ensure", "ensure must not be called"))
            }
            _ => Ok(Value::Null),
        }
    }

    fn handle_file_store(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "put" => {
                let req: PutFileReq = decode(input)?;
                let idx = self.next_file_id.fetch_add(1, Ordering::SeqCst);
                let raw = STANDARD
                    .decode(req.bytes_base64.as_deref().unwrap_or_default())
                    .unwrap_or_default();
                let id = format!("att_{idx}");
                self.stored_bytes.lock().unwrap().insert(id.clone(), raw.clone());
                let att = AttachmentRef {
                    id,
                    name: req.name.clone(),
                    mime_type: req.mime_type.clone(),
                    size_bytes: raw.len() as u64,
                };
                let mut meta = encode(&att)?;
                meta["scope_id"] = json!(req.scope_id);
                meta["created_at_ms"] = json!(0);
                self.metadata.lock().unwrap().insert(att.id.clone(), meta);
                self.puts.lock().unwrap().push(req);
                encode(&att)
            }
            "get_meta" => {
                let id = input["id"].as_str().unwrap();
                self.lookups.lock().unwrap().push(id.to_owned());
                self.metadata.lock().unwrap().get(id).cloned()
                    .ok_or_else(|| HostError::new("not_found", "missing file"))
            }
            "read_bytes" => {
                let req: nacho_contracts::file_store::ReadBytesReq = decode(input)?;
                self.reads.lock().unwrap().push((req.id.clone(), req.max_bytes));
                let stored = self.stored_bytes.lock().unwrap();
                let bytes = stored.get(&req.id).ok_or_else(|| HostError::new("not_found", "missing"))?;
                encode(&nacho_contracts::file_store::ReadBytesRes { size_bytes: bytes.len() as u64, bytes_base64: STANDARD.encode(bytes) })
            }
            "delete" => {
                let req: DeleteFileReq = decode(input)?;
                self.deleted_ids.lock().unwrap().push(req.id);
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown_method", format!("file_store.{method}"))),
        }
    }
}

impl Host for AttachmentHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match (service, method) {
                (services::FS_LOCAL, _) => {
                    self.fs_local_calls.fetch_add(1, Ordering::SeqCst);
                    Err(HostError::new("forbidden", "fs_local must never be called"))
                }
                (services::PROJECTS, _) => {
                    self.projects_calls.fetch_add(1, Ordering::SeqCst);
                    Err(HostError::new("forbidden", "projects must never be called"))
                }
                (services::COMPUTE, _) => {
                    self.handle_compute(method, input)
                }
                (services::FILE_STORE, _) => self.handle_file_store(method, input),
                (services::STORAGE, "log_append") if *self.fail_log_append.lock().unwrap() => {
                    Err(HostError::new("storage_error", "append failed after attempt"))
                }
                (services::STORAGE, "kv_put") if *self.fail_runtime_save.lock().unwrap() && input["namespace"] == store::NS_SESS => {
                    Err(HostError::new("storage_error", "runtime commit failed"))
                }
                (services::STORAGE, "kv_put")
                    if *self.fail_client_post_put.lock().unwrap()
                        && input["namespace"] == store::NS_CLIENT_POST =>
                {
                    Err(HostError::new("storage_error", "client_post dedupe write failed"))
                }
                _ => self.inner.call(service, method, input).await,
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit_intercept(topic, data)
    }
}

fn state_with_export() -> (RoomsState, Arc<FakeExportTransfer>) {
    let transfer = Arc::new(FakeExportTransfer::default());
    let state = RoomsState::new(RoomsConfig::default())
        .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>));
    (state, transfer)
}

async fn invoke_post(
    state: &RoomsState,
    host: &AttachmentHost,
    room_id: &str,
    session_id: &str,
    args: Value,
) -> InvokeToolRes {
    crate::tools::invoke_tool_for_session(
        state,
        host,
        crate::tools::ToolTarget {
            room_id,
            session_id,
            tool_name: "post",
        },
        args,
    )
    .await
    .unwrap()
}

fn sample_file() -> AttachmentRef {
    AttachmentRef {
        id: "test-file".to_owned(),
        name: "sample.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        size_bytes: 7,
    }
}

#[tokio::test]
async fn session_post_ignores_undeclared_attachments() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let sid = &created.root_session.id;
    let file = sample_file();
    let empty = tool_call(&state, &host, sid, "post", json!({ "attachments": [file] })).await;
    assert!(!empty.ok);
    assert!(empty.summary.contains("invalid_argument"));

    let args = json!({ "text": "hello", "attachments": [file] });
    let sent = tool_call(&state, &host, sid, "post", args).await;
    assert!(sent.ok);
    let post: PostRes = serde_json::from_str(&sent.output).unwrap();
    assert!(post.attachments.is_empty());
    let feed = store::read_feed(&host, &created.room.id, 0, None).await.unwrap();
    assert_eq!(feed.len(), 1);
    assert_eq!(feed[0].post.text, "hello");
    assert!(feed[0].attachments.is_empty());
    assert!(feed[0].post.attachments.is_empty());
}

#[tokio::test]
async fn owner_uploads_and_engine_notices_retain_typed_attachments() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room = &created.room.id;
    let sid = &created.root_session.id;
    let file = sample_file();
    let upload = json!({ "room_id": room, "attachments": [file] });
    let dm = json!({ "room_id": room, "session_id": sid, "attachments": [file] });
    let notice = json!({ "room_id": room, "text": "done", "attachments": [file] });
    let results = [
        (owner_call(&state, &host, "owner_post", upload).await, Principal::Owner, Surface::Feed),
        (owner_call(&state, &host, "owner_dm", dm).await, Principal::Owner, Surface::Dm),
        (link_call(&state, &host, "post_notice", notice).await, Principal::Engine, Surface::Engine),
    ];
    let feed = store::read_feed(&host, room, 0, None).await.unwrap();
    for (result, from, surface) in results {
        let post: PostRes = decode(result.unwrap()).unwrap();
        assert_eq!(post.attachments.as_slice(), std::slice::from_ref(&file));
        let entry = feed.iter().find(|entry| entry.id == post.event_id).unwrap();
        assert_eq!(entry.from, from);
        assert_eq!(entry.surface, surface);
        assert_eq!(entry.attachments, post.attachments);
        assert_eq!(entry.post.attachments, post.attachments);
    }
}

#[tokio::test]
async fn workspace_rel_path_rejects_invalid_paths_before_touching_services() {
    let (state, transfer) = state_with_export();
    let host = AttachmentHost::default();
    let created = setup_room(&state, &host.inner).await;
    let (room_id, sid) = (&created.room.id, &created.root_session.id);

    let too_long = "a".repeat(MAX_PATH_BYTES + 1);
    let invalid = vec![
        "",
        "   ",
        "/etc/passwd",
        "\\windows\\path",
        "dir\\file.png",
        "a\0b.png",
        "a\rb.png",
        "a\nb.png",
        "a\x07b.png",
        "a//b.png",
        "a/",
        "./a.png",
        "a/./b.png",
        "../secret.txt",
        "a/../b.png",
        ".",
        "..",
        too_long.as_str(),
    ];
    for bad in invalid {
        assert!(WorkspaceRelPath::parse(bad).is_err(), "expected reject: {bad:?}");
        let res = invoke_post(&state, &host, room_id, sid, json!({ "paths": [bad] })).await;
        assert!(!res.ok, "expected tool error for {bad:?}");
    }

    let too_many: Vec<String> = (0..=MAX_PATHS_PER_POST)
        .map(|i| format!("file_{i}.bin"))
        .collect();
    let res = invoke_post(&state, &host, room_id, sid, json!({ "paths": too_many })).await;
    assert!(!res.ok);
    assert!(transfer.calls.lock().unwrap().is_empty());
    assert!(host.puts.lock().unwrap().is_empty());
    assert_eq!(host.ensure_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn post_paths_hard_fails_without_transfer_or_pin_and_never_touches_local_fs() {
    let host = AttachmentHost::default();
    let unconfigured = RoomsState::new(RoomsConfig::default());
    let created = setup_room(&unconfigured, &host.inner).await;
    let res = invoke_post(
        &unconfigured,
        &host,
        &created.room.id,
        &created.root_session.id,
        json!({ "paths": ["out/shot.png"] }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.summary.contains("compute_unavailable"));

    let (state, _) = state_with_export();
    for (pin, compute_absent) in [(None, false), (None, true)] {
        let host = AttachmentHost::default();
        *host.pin.lock().unwrap() = pin;
        *host.compute_absent.lock().unwrap() = compute_absent;
        let created = setup_room(&state, &host.inner).await;
        let res = invoke_post(
            &state,
            &host,
            &created.room.id,
            &created.root_session.id,
            json!({ "text": "here", "paths": ["out/shot.png"] }),
        )
        .await;
        assert!(!res.ok);
        assert!(res.summary.contains("sandbox_required"));
        assert_eq!(host.fs_local_calls.load(Ordering::SeqCst), 0);
        assert_eq!(host.projects_calls.load(Ordering::SeqCst), 0);
        assert_eq!(host.ensure_calls.load(Ordering::SeqCst), 0);
        assert!(host.puts.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn post_paths_requires_awake_live_identity_and_rejects_omitted_or_changed_identity() {
    let (state, transfer) = state_with_export();
    let host = AttachmentHost::default();
    let created = setup_room(&state, &host.inner).await;
    let (room_id, sid) = (&created.room.id, &created.root_session.id);

    for non_awake in [
        ComputeState::None,
        ComputeState::IsolateOnly,
        ComputeState::Sleeping,
        ComputeState::Waking,
    ] {
        *host.compute_state.lock().unwrap() = non_awake;
        let res = invoke_post(&state, &host, room_id, sid, json!({ "paths": ["a.bin"] })).await;
        assert!(!res.ok);
        assert!(res.summary.contains("compute_unavailable"));
    }
    assert_eq!(host.ensure_calls.load(Ordering::SeqCst), 0);

    *host.compute_state.lock().unwrap() = ComputeState::Awake;
    host.pin.lock().unwrap().as_mut().unwrap().generation = None;
    transfer.queue_file(b"first", "", "ws-1");
    let res = invoke_post(&state, &host, room_id, sid, json!({ "paths": ["a.bin"] })).await;
    assert!(!res.ok);
    assert!(res.summary.contains("sandbox_generation_changed"));

    transfer.queue_file(b"first", "gen-1", "");
    let res = invoke_post(&state, &host, room_id, sid, json!({ "paths": ["a.bin"] })).await;
    assert!(!res.ok);
    assert!(res.summary.contains("sandbox_generation_changed"));

    transfer.queue_file(b"first", "gen-1", "ws-1");
    transfer.queue_file(b"second", "gen-2", "ws-1");
    let res = invoke_post(
        &state,
        &host,
        room_id,
        sid,
        json!({ "paths": ["a.bin", "b.bin"] }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.summary.contains("sandbox_generation_changed"));
    assert_eq!(host.deleted_ids.lock().unwrap().as_slice(), &["att_1"]);

    host.deleted_ids.lock().unwrap().clear();
    transfer.queue_file(b"first", "gen-1", "ws-1");
    transfer.queue_file(b"second", "gen-1", "ws-2");
    let res = invoke_post(
        &state,
        &host,
        room_id,
        sid,
        json!({ "paths": ["a.bin", "b.bin"] }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.summary.contains("sandbox_generation_changed"));
    assert_eq!(host.deleted_ids.lock().unwrap().as_slice(), &["att_2"]);
    assert!(store::read_feed(&host.inner, room_id, 0, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn post_paths_attaches_binary_fidelity_and_passive_magic_byte_mime() {
    let (state, transfer) = state_with_export();
    let host = AttachmentHost::default();
    let created = setup_room(&state, &host.inner).await;
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0xFF, 0xFE, 0x00, 0x80];
    let svg_bytes = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
    let bin_bytes = vec![0x00, 0xFF, 0x10, 0x20];
    transfer.queue_file(&png_bytes, "gen-1", "ws-1");
    transfer.queue_file(svg_bytes, "gen-1", "ws-1");
    transfer.queue_file(&bin_bytes, "gen-1", "ws-1");

    let res = invoke_post(
        &state,
        &host,
        &created.room.id,
        &created.root_session.id,
        json!({
            "text": "artifacts",
            "paths": ["dir/shot.txt", "fake.png", "raw.bin"],
            "attachments": [sample_file()]
        }),
    )
    .await;
    assert!(res.ok, "unexpected error: {} {}", res.summary, res.output);
    let post: PostRes = serde_json::from_str(&res.output).unwrap();
    assert_eq!(post.attachments.len(), 3);
    assert_eq!(post.attachments[0].name, "shot.txt");
    assert_eq!(post.attachments[0].mime_type, "image/png");
    assert_eq!(post.attachments[1].name, "fake.png");
    assert_eq!(post.attachments[1].mime_type, "application/octet-stream");
    assert_eq!(post.attachments[2].name, "raw.bin");
    assert_eq!(post.attachments[2].mime_type, "application/octet-stream");
    assert_eq!(host.puts.lock().unwrap()[0].scope_id, created.room.id);
    assert_eq!(host.stored_bytes.lock().unwrap()["att_1"], png_bytes);
    assert_eq!(host.stored_bytes.lock().unwrap()["att_2"], svg_bytes);
    assert_eq!(host.stored_bytes.lock().unwrap()["att_3"], bin_bytes);
    assert_eq!(detect_mime_type(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
    assert_eq!(detect_mime_type(b"GIF89a..."), "image/gif");
    assert_eq!(detect_mime_type(b"RIFF\x00\x00\x00\x00WEBP"), "image/webp");
    assert!(!res.output.contains("/box/"));
    assert!(!res.output.contains("/home/"));
}

#[tokio::test]
async fn post_paths_enforces_per_file_batch_raw_and_encoded_caps() {
    let (state, transfer) = state_with_export();
    let host = AttachmentHost::default();
    let created = setup_room(&state, &host.inner).await;
    let (room_id, sid) = (&created.room.id, &created.root_session.id);

    let oversize = vec![0u8; MAX_FILE_RAW_BYTES + 1];
    transfer.queue_file(&oversize, "gen-1", "ws-1");
    let res = invoke_post(&state, &host, room_id, sid, json!({ "paths": ["big.bin"] })).await;
    assert!(!res.ok);
    assert!(res.summary.contains("payload_too_large"));
    assert!(host.puts.lock().unwrap().is_empty());

    let nine_mib = vec![1u8; 9 * 1024 * 1024];
    let eight_mib = vec![2u8; 8 * 1024 * 1024];
    transfer.queue_file(&nine_mib, "gen-1", "ws-1");
    transfer.queue_file(&eight_mib, "gen-1", "ws-1");
    let res = invoke_post(
        &state,
        &host,
        room_id,
        sid,
        json!({ "paths": ["one.bin", "two.bin"] }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.summary.contains("payload_too_large"));
    let calls = transfer.calls.lock().unwrap().clone();
    assert_eq!(calls[1].max_bytes, MAX_FILE_RAW_BYTES);
    assert_eq!(calls[2].max_bytes, MAX_BATCH_RAW_BYTES - nine_mib.len());
    assert_eq!(host.deleted_ids.lock().unwrap().as_slice(), &["att_1"]);

    transfer.replies.lock().unwrap().push_back(Ok(ExportWorkspaceFileRes {
        bytes_base64: "A".repeat(MAX_BATCH_ENCODED_BYTES + 4),
        size_bytes: 12,
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
    }));
    let puts_before = host.puts.lock().unwrap().len();
    let res = invoke_post(&state, &host, room_id, sid, json!({ "paths": ["inflated.bin"] })).await;
    assert!(!res.ok);
    assert!(res.summary.contains("payload_too_large"));
    assert_eq!(host.puts.lock().unwrap().len(), puts_before);
}

#[tokio::test]
async fn post_paths_dedupes_concurrent_client_id_without_reexport() {
    let (state, transfer) = state_with_export();
    let state = Arc::new(state);
    let host = Arc::new(AttachmentHost::default());
    let created = setup_room(&state, &host.inner).await;
    let (room_id, sid) = (created.room.id.clone(), created.root_session.id.clone());

    let barrier = Arc::new(Barrier::default());
    *transfer.barrier.lock().unwrap() = Some(Arc::clone(&barrier));
    transfer.queue_file(b"hello", "gen-1", "ws-1");
    let args = json!({ "text": "once", "paths": ["a.txt"], "client_id": "cid-1" });

    let (s1, h1, r1, sid1, a1) = (
        Arc::clone(&state),
        Arc::clone(&host),
        room_id.clone(),
        sid.clone(),
        args.clone(),
    );
    let first = tokio::spawn(async move { invoke_post(&s1, &h1, &r1, &sid1, a1).await });
    barrier.entered.notified().await;

    let (s2, h2, r2, sid2, a2) = (Arc::clone(&state), Arc::clone(&host), room_id, sid, args);
    let second = tokio::spawn(async move { invoke_post(&s2, &h2, &r2, &sid2, a2).await });
    tokio::task::yield_now().await;
    barrier.release.notify_one();

    let (res1, res2) = tokio::join!(first, second);
    let (res1, res2) = (res1.unwrap(), res2.unwrap());
    assert!(res1.ok && res2.ok);
    assert_eq!(res1.output, res2.output);
    assert_eq!(transfer.calls.lock().unwrap().len(), 1);
    assert_eq!(host.puts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn post_paths_cleans_up_pre_append_failures_and_preserves_post_append_blobs() {
    let (state, transfer) = state_with_export();
    let host = AttachmentHost::default();
    let created = setup_room(&state, &host.inner).await;
    let (room_id, sid) = (&created.room.id, &created.root_session.id);

    transfer.queue_file(b"pre-fail", "gen-1", "ws-1");
    let bad_mention = invoke_post(
        &state,
        &host,
        room_id,
        sid,
        json!({ "text": "x", "paths": ["b.txt"], "mentions": ["@bad mention!"] }),
    )
    .await;
    assert!(!bad_mention.ok);
    assert_eq!(host.deleted_ids.lock().unwrap().as_slice(), &["att_1"]);

    host.deleted_ids.lock().unwrap().clear();
    transfer.queue_file(b"post-fail-1", "gen-1", "ws-1");
    *host.fail_log_append.lock().unwrap() = true;
    let append_err = invoke_post(
        &state,
        &host,
        room_id,
        sid,
        json!({ "text": "x", "paths": ["c.txt"] }),
    )
    .await;
    assert!(!append_err.ok);
    assert!(host.deleted_ids.lock().unwrap().is_empty());

    *host.fail_log_append.lock().unwrap() = false;
    *host.fail_client_post_put.lock().unwrap() = true;
    transfer.queue_file(b"post-fail-2", "gen-1", "ws-1");
    let dedupe_err = invoke_post(
        &state,
        &host,
        room_id,
        sid,
        json!({ "text": "x", "paths": ["d.txt"], "client_id": "cid-2" }),
    )
    .await;
    assert!(!dedupe_err.ok);
    assert!(host.deleted_ids.lock().unwrap().is_empty());
}
