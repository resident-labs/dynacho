use super::*;
use crate::attachment_delivery::{offer, snapshot, stage};
use crate::{AttachmentBatch, AttachmentImport, AttachmentImportResult, AttachmentTransfer};
use dyna_session_contracts::ComputeReady;

#[derive(Default)]
struct Transfer {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    calls: Mutex<Vec<String>>,
    barrier: Mutex<Option<Arc<Barrier>>>,
    lose_at: Mutex<Option<String>>,
}

impl AttachmentTransfer for Transfer {
    fn import_if_absent<'a>(
        &'a self,
        req: AttachmentImport<'a>,
    ) -> nacho_kernel::BoxFuture<'a, AttachmentImportResult> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(req.path.into());
            let barrier = self.barrier.lock().unwrap().take();
            if let Some(b) = barrier {
                b.entered.notify_one();
                b.release.notified().await;
            }
            assert_eq!(req.admitted.generation, "new-gen");
            if self.lose_at.lock().unwrap().as_deref() == Some(req.path) {
                return AttachmentImportResult::WorkspaceLost;
            }
            let mut files = self.files.lock().unwrap();
            if let Some(old) = files.get(req.path) {
                if *old == req.bytes {
                    AttachmentImportResult::Identical
                } else {
                    AttachmentImportResult::Conflict
                }
            } else {
                files.insert(req.path.into(), req.bytes);
                AttachmentImportResult::Created
            }
        })
    }
}

struct Fixture {
    state: RoomsState,
    host: AttachmentHost,
    transfer: Arc<Transfer>,
    room: String,
    root: String,
    sid: String,
}

impl Fixture {
    async fn new(enabled: bool) -> Self {
        let transfer = Arc::new(Transfer::default());
        let state = RoomsState::new(RoomsConfig::default()).with_attachment_transfer(
            enabled.then(|| transfer.clone() as Arc<dyn AttachmentTransfer>),
        );
        let host = AttachmentHost::default();
        let room = setup_room(&state, &host.inner).await;
        let root = room.root_session.id;
        let room = room.room.id;
        let sid = start_child(&state, &host.inner, &room, "worker", &root)
            .await
            .session
            .id;
        set_active_turn(&state, &host.inner, &room, &sid, "t1").await;
        Self {
            state,
            host,
            transfer,
            room,
            root,
            sid,
        }
    }

    async fn post(&self, ids: &[&str]) -> u64 {
        let refs: Vec<_> = ids
            .iter()
            .map(|&id| {
                let file = AttachmentRef {
                    id: id.into(),
                    name: format!("{id} data.txt"),
                    mime_type: "text/plain".into(),
                    size_bytes: 3,
                };
                let mut meta = json!(file);
                meta["scope_id"] = json!(self.room);
                meta["created_at_ms"] = json!(0);
                self.host.metadata.lock().unwrap().insert(id.into(), meta);
                self.host
                    .stored_bytes
                    .lock()
                    .unwrap()
                    .insert(id.into(), b"abc".to_vec());
                file
            })
            .collect();
        let post: PostRes = decode(
            owner_call(
                &self.state,
                &self.host.inner,
                "owner_dm",
                json!({"session_id": self.sid, "room_id": self.room, "attachments": refs}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        post.seq
    }

    async fn claim(&self, step: u32) -> Vec<PreModelMessage> {
        pre_model::on_pre_model_local(
            &self.state,
            &self.host,
            pre_model_payload(self.sid.clone(), 1, step, Vec::new()),
        )
        .await
        .unwrap()
        .messages
    }

    async fn path(&self, id: &str) -> Option<String> {
        offer(&self.state, &self.host, &self.sid, id).await.unwrap()
    }

    async fn pending(&self) -> Option<AttachmentBatch> {
        snapshot(&self.state, &self.host, &self.sid).await.unwrap()
    }

    fn identity(&self) -> ComputeReady {
        ComputeReady {
            session_id: self.sid.clone(),
            provider_id: "provider".into(),
            service: "compute.test".into(),
            generation: "new-gen".into(),
            workspace_id: "sandbox".into(),
        }
    }

    async fn stage(&self, batch: AttachmentBatch) -> Result<(), HostError> {
        stage(&self.state, &self.host, batch, &self.identity()).await
    }

    fn restart(&mut self) {
        self.state = RoomsState::new(RoomsConfig::default())
            .with_attachment_transfer(Some(self.transfer.clone()));
    }
}

#[tokio::test]
async fn disabled_claims_and_pre_model_cache_do_not_authorize_paths() {
    let mut f = Fixture::new(false).await;
    f.post(&["inline"]).await;
    let messages = f.claim(1).await;
    assert!(
        messages
            .iter()
            .any(|m| m.attachments.iter().any(|a| a.id == "inline"))
    );
    assert!(f.path("inline").await.is_none());
    f.restart();
    assert_eq!(f.claim(1).await, messages);
    assert!(f.path("inline").await.is_none());
    assert!(f.pending().await.is_none());
    assert!(f.host.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_a_recipient_path_offer_survives_restart_clear_and_failed_admission() {
    let mut f = Fixture::new(true).await;
    f.post(&["image", "inline"]).await;
    assert!(f.path("image").await.is_none());
    f.claim(1).await;
    assert!(f.pending().await.is_none());
    assert!(
        offer(&f.state, &f.host, &f.root, "image")
            .await
            .unwrap()
            .is_none()
    );
    let path = f.path("image").await.unwrap();
    assert_eq!(path, ".attachments/image/image_data.txt");
    drop(f.pending().await.unwrap());
    let wrong = ComputeReady {
        session_id: f.root.clone(),
        ..f.identity()
    };
    assert!(
        stage(&f.state, &f.host, f.pending().await.unwrap(), &wrong)
            .await
            .is_err()
    );
    crate::workspace::clear_bound_sandbox(&f.host, &f.sid)
        .await
        .unwrap();
    assert!(f.host.reads.lock().unwrap().is_empty());
    f.restart();
    let stale = f.pending().await.unwrap();
    f.stage(f.pending().await.unwrap()).await.unwrap();
    assert_eq!(f.transfer.files.lock().unwrap()[&path], b"abc");
    assert_eq!(*f.host.reads.lock().unwrap(), [(String::from("image"), 3)]);
    f.transfer.files.lock().unwrap().clear();
    f.restart();
    f.stage(stale).await.unwrap();
    assert!(f.path("image").await.is_none());
    assert!(f.pending().await.is_none());
    assert!(f.transfer.files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn requeue_cannot_reoffer_but_a_new_dm_with_the_same_id_can() {
    use dyna_room::types::{TurnCause, TurnOutcome};
    let f = Fixture::new(true).await;
    let seq = f.post(&["x", "x"]).await;
    f.claim(1).await;
    let path = f.path("x").await.unwrap();
    let stale = f.pending().await.unwrap();
    f.stage(f.pending().await.unwrap()).await.unwrap();
    f.transfer.files.lock().unwrap().remove(&path);
    crate::account_switch::remember(
        &f.host,
        &f.sid,
        crate::account_switch::FreshSwitchRecord {
            provider_id: "codex".into(),
            from_account_id: "old".into(),
            room_turn_id: Some("t1".into()),
        },
    )
    .await
    .unwrap();
    wake::settle_active_turn(
        &f.state,
        &f.host,
        wake::SettleRequest {
            room_id: f.room.clone(),
            session_id: f.sid.clone(),
            turn_id: "t1".into(),
            outcome: TurnOutcome::Failed,
            cause: TurnCause::InputUnsent,
            final_text: String::new(),
            error: "quota".into(),
        },
    )
    .await
    .unwrap();
    let rt = load_session(&f.state, &f.host, &f.room, &f.sid)
        .await
        .unwrap()
        .value;
    assert!(
        rt.open_deliveries
            .iter()
            .any(|d| d.seq == seq && d.state == DeliveryState::Pending)
    );
    set_active_turn(&f.state, &f.host.inner, &f.room, &f.sid, "t2").await;
    let replay = f.claim(2).await;
    assert!(replay.iter().any(|m| !m.attachments.is_empty()));
    assert!(f.path("x").await.is_none());
    assert!(f.post(&["x"]).await > seq);
    f.claim(3).await;
    assert_eq!(f.path("x").await.unwrap(), path);
    f.stage(stale).await.unwrap();
    assert!(f.transfer.files.lock().unwrap().is_empty());
    f.stage(f.pending().await.unwrap()).await.unwrap();
    assert_eq!(f.transfer.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn in_flight_batch_coalesces_pending_ids_and_preserves_new_offers() {
    let f = Fixture::new(true).await;
    f.post(&["x"]).await;
    f.claim(1).await;
    let x = f.path("x").await.unwrap();
    let batch = f.pending().await.unwrap();
    let b = Arc::new(Barrier::default());
    *f.transfer.barrier.lock().unwrap() = Some(b.clone());
    let concurrent = async {
        b.entered.notified().await;
        f.post(&["x", "y"]).await;
        f.claim(2).await;
        assert_eq!(f.path("x").await.unwrap(), x);
        let y = f.path("y").await.unwrap();
        b.release.notify_one();
        y
    };
    let (staged, y) = tokio::join!(f.stage(batch), concurrent);
    staged.unwrap();
    assert_eq!(
        f.transfer.calls.lock().unwrap().as_slice(),
        std::slice::from_ref(&x)
    );
    assert!(f.path("x").await.is_none());
    f.stage(f.pending().await.unwrap()).await.unwrap();
    assert_eq!(*f.transfer.calls.lock().unwrap(), [x, y]);
}

#[tokio::test]
async fn close_during_transfer_revokes_offers_without_resurrecting_runtime() {
    let f = Fixture::new(true).await;
    f.post(&["x"]).await;
    f.claim(1).await;
    f.path("x").await.unwrap();
    let stale = f.pending().await.unwrap();
    let batch = f.pending().await.unwrap();
    let b = Arc::new(Barrier::default());
    *f.transfer.barrier.lock().unwrap() = Some(b.clone());
    let close = async {
        b.entered.notified().await;
        owner_call(
            &f.state,
            &f.host.inner,
            "owner_close_session",
            json!({"room_id": f.room, "session_id": f.sid}),
        )
        .await
        .unwrap();
        b.release.notify_one();
    };
    let (staged, ()) = tokio::join!(f.stage(batch), close);
    staged.unwrap();
    f.stage(stale).await.unwrap();
    assert_eq!(f.transfer.calls.lock().unwrap().len(), 1);
    let rt = load_session(&f.state, &f.host, &f.room, &f.sid)
        .await
        .unwrap()
        .value;
    assert!(rt.delivery_files.is_empty());
    assert!(f.path("x").await.is_none());
}

#[tokio::test]
async fn retires_mixed_results_and_stops_at_workspace_loss() {
    let f = Fixture::new(true).await;
    let ids = ["conflict", "missing", "size", "ok", "same", "lost", "later"];
    f.post(&ids).await;
    f.claim(1).await;
    let mut paths = Vec::new();
    for id in ids {
        paths.push(f.path(id).await.unwrap());
    }
    {
        let mut dest = f.transfer.files.lock().unwrap();
        dest.insert(paths[0].clone(), b"edited".to_vec());
        dest.insert(paths[4].clone(), b"abc".to_vec());
        *f.transfer.lose_at.lock().unwrap() = Some(paths[5].clone());
        let mut store = f.host.stored_bytes.lock().unwrap();
        store.remove("missing");
        store.insert("size".into(), b"xx".to_vec());
    }
    let err = f.stage(f.pending().await.unwrap()).await.unwrap_err();
    assert!(err.message.contains("5 attachment(s) not delivered"));
    assert!(err.message.contains("preserved"));
    assert_eq!(f.host.reads.lock().unwrap().len(), 6);
    assert_eq!(f.transfer.calls.lock().unwrap().len(), 4);
    assert_eq!(f.transfer.files.lock().unwrap()[&paths[0]], b"edited");
    assert_eq!(f.transfer.files.lock().unwrap()[&paths[3]], b"abc");
    assert!(f.pending().await.is_none());
    assert!(f.path("later").await.is_none());
}

#[tokio::test]
async fn failed_outcome_commit_blocks_dispatch_and_replays_only_on_explicit_stage() {
    let mut f = Fixture::new(true).await;
    f.post(&["x"]).await;
    f.claim(1).await;
    let path = f.path("x").await.unwrap();
    *f.host.fail_runtime_save.lock().unwrap() = true;
    let err = f.stage(f.pending().await.unwrap()).await.unwrap_err();
    assert_eq!(err.code, "storage_error");
    assert_eq!(f.transfer.files.lock().unwrap()[&path], b"abc");
    f.restart();
    *f.host.fail_runtime_save.lock().unwrap() = false;
    assert_eq!(f.transfer.calls.lock().unwrap().len(), 1);
    f.stage(f.pending().await.unwrap()).await.unwrap();
    assert_eq!(f.transfer.calls.lock().unwrap().len(), 2);
    assert!(f.pending().await.is_none());
}

#[tokio::test]
async fn older_deferred_delivery_remains_eligible_after_newer_steer_is_claimed() {
    let f = Fixture::new(true).await;
    let seq = f.post(&["deferred"]).await;
    f.post(&["newer"]).await;
    {
        let mut rt = load_session(&f.state, &f.host, &f.room, &f.sid)
            .await
            .unwrap();
        rt.value
            .open_deliveries
            .iter_mut()
            .find(|d| d.seq == seq)
            .unwrap()
            .wake = false;
        rt.save(&f.host).await.unwrap();
    }
    f.claim(1).await;
    assert!(f.path("newer").await.is_some());
    assert!(f.path("deferred").await.is_none());
    let tree = ops::load_tree(&f.host, &f.room).await.unwrap();
    let mut rt = load_session(&f.state, &f.host, &f.room, &f.sid)
        .await
        .unwrap();
    crate::claim::claim_pending_steers(
        &f.host,
        &mut rt.value,
        &crate::claim::Claim {
            room_id: &f.room,
            viewer: &f.sid,
            tree: &tree,
            turn_id: "t2",
            steered: false,
            take_queued: true,
        },
        true,
    )
    .await
    .unwrap();
    rt.save(&f.host).await.unwrap();
    drop(rt);
    assert!(f.path("deferred").await.is_some());
}

#[tokio::test]
async fn overlapping_admissions_recheck_after_the_first_commits() {
    let f = Fixture::new(true).await;
    f.post(&["x"]).await;
    f.claim(1).await;
    let path = f.path("x").await.unwrap();
    let first = f.pending().await.unwrap();
    let second = f.pending().await.unwrap();
    let b = Arc::new(Barrier::default());
    *f.transfer.barrier.lock().unwrap() = Some(b.clone());
    let owner = async {
        f.stage(first).await.unwrap();
        assert!(f.transfer.files.lock().unwrap().remove(&path).is_some());
    };
    let waiter = async {
        b.entered.notified().await;
        let mut second = std::pin::pin!(f.stage(second));
        tokio::select! {
            biased;
            result = &mut second => panic!("overlapping stage did not wait: {result:?}"),
            () = std::future::ready(()) => (),
        };
        b.release.notify_one();
        second.await.unwrap();
    };
    tokio::join!(owner, waiter);
    assert_eq!(f.host.reads.lock().unwrap().len(), 1);
    assert_eq!(f.transfer.calls.lock().unwrap().len(), 1);
    assert!(f.transfer.files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn repeated_same_file_claims_in_one_turn_do_not_grow_attachment_history() {
    let f = Fixture::new(true).await;
    for _ in 0..128 {
        f.post(&["shared"]).await;
    }
    let messages = f.claim(1).await;
    assert_eq!(
        messages
            .iter()
            .filter(|m| !m.attachments.is_empty())
            .count(),
        128
    );
    let rt = load_session(&f.state, &f.host, &f.room, &f.sid)
        .await
        .unwrap()
        .value;
    assert_eq!(
        rt.open_deliveries
            .iter()
            .filter(|d| !d.attachment_claimed.is_unclaimed())
            .count(),
        128
    );
    let policy = json!(rt.delivery_files);
    assert_eq!(policy["files"].as_array().unwrap().len(), 1);
    assert_eq!(policy["groups"].as_object().unwrap().len(), 1);
    assert!(serde_json::to_vec(&policy).unwrap().len() < 220);
    assert!(f.path("shared").await.is_some());
    f.stage(f.pending().await.unwrap()).await.unwrap();
    assert_eq!(f.transfer.calls.lock().unwrap().len(), 1);
}
