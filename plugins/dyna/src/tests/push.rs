use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_ops::DynaOpsNativePlugin;
use dyna_session_contracts::{ComputeReady, TOPIC_COMPUTE_READY};
use nacho_contracts::accounts::AccountCredentialRes;
use nacho_contracts::compute::{
    ComputePin, ComputeState, ComputeStatus, ComputeTier, SessionComputeRes,
};
use nacho_contracts::github::{GithubAuthMode, GithubStatusRes};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use nacho_tools_core::ToolsCoreNativePlugin;

use super::*;
use crate::attachments::{
    ComputeExportError, ComputeExportTransfer, ExportChangesFuture, ExportFuture,
    ExportWorkspaceChangesReq, ExportWorkspaceChangesRes, ExportWorkspaceFileReq,
    ExportedChangeEntry, MarkPublishedFuture, MarkWorkspacePublishedReq, MarkWorkspacePublishedRes,
    WorkspaceIdentity, WorkspaceIdentityFuture, WorkspaceIdentityReq,
};
use crate::hydrate::{
    CheckoutBinding, CheckoutBindingState, ComputeCheckoutProbeState, ComputeHydrateStatus,
    ComputeHydrateTransfer, HydrateComputeRepoReq, HydrateComputeRepoRes, HydrateFuture,
    NS_PUSH_BINDING, ProbeComputeRepoReq, ProbeComputeRepoRes, ProbeFuture, push_binding_key,
};
use crate::ops::ExecuteApprovedReq;
use crate::push::PUSH_OP_KIND;
use crate::push_store::NS_PUSH_SLOT;
use crate::room_settings::{RegisterRepoReq, UnregisterRepoReq, register_repo, unregister_repo};

pub(super) const SHA_PARENT_1: &str = "1111111111111111111111111111111111111111";
pub(super) const SHA_PARENT_2: &str = "2222222222222222222222222222222222222222";
pub(super) const SHA_PARENT_3: &str = "3333333333333333333333333333333333333333";
pub(super) const SHA_TREE_0: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(super) const SHA_TREE_1: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
pub(super) const SHA_TREE_2: &str = "cccccccccccccccccccccccccccccccccccccccc";
pub(super) const SHA_HEAD_0: &str = "dddddddddddddddddddddddddddddddddddddddd";
pub(super) const SHA_HEAD_1: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
pub(super) const SHA_HEAD_2: &str = "ffffffffffffffffffffffffffffffffffffffff";

pub(super) struct FakePushTransfer {
    pub(super) identity: Mutex<WorkspaceIdentity>,
    pub(super) export_calls: Mutex<Vec<ExportWorkspaceChangesReq>>,
    export_replies: Mutex<VecDeque<Result<ExportWorkspaceChangesRes, ComputeExportError>>>,
    pub(super) mark_calls: Mutex<Vec<MarkWorkspacePublishedReq>>,
    mark_replies: Mutex<VecDeque<Result<MarkWorkspacePublishedRes, ComputeExportError>>>,
    timeline: Mutex<Vec<String>>,
}

impl Default for FakePushTransfer {
    fn default() -> Self {
        Self {
            identity: Mutex::new(WorkspaceIdentity {
                generation: "gen-1".to_owned(),
                workspace_id: "ws-1".to_owned(),
            }),
            export_calls: Mutex::new(Vec::new()),
            export_replies: Mutex::new(VecDeque::new()),
            mark_calls: Mutex::new(Vec::new()),
            mark_replies: Mutex::new(VecDeque::new()),
            timeline: Mutex::new(Vec::new()),
        }
    }
}

impl FakePushTransfer {
    pub(super) fn queue_export(&self, res: ExportWorkspaceChangesRes) {
        self.export_replies.lock().unwrap().push_back(Ok(res));
    }

    fn queue_mark_err(&self, code: &str, msg: &str) {
        self.mark_replies
            .lock()
            .unwrap()
            .push_back(Err(ComputeExportError::new(code, msg)));
    }
}

impl ComputeExportTransfer for FakePushTransfer {
    fn export_workspace_file<'a>(&'a self, _req: ExportWorkspaceFileReq) -> ExportFuture<'a> {
        Box::pin(async { Err(ComputeExportError::new("unsupported", "unused")) })
    }

    fn resolve_workspace_identity<'a>(
        &'a self,
        _req: WorkspaceIdentityReq,
    ) -> WorkspaceIdentityFuture<'a> {
        Box::pin(async move { Ok(self.identity.lock().unwrap().clone()) })
    }

    fn export_workspace_changes<'a>(
        &'a self,
        req: ExportWorkspaceChangesReq,
    ) -> ExportChangesFuture<'a> {
        Box::pin(async move {
            self.timeline.lock().unwrap().push("export".to_owned());
            self.export_calls.lock().unwrap().push(req);
            self.export_replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ComputeExportError::new("no_reply", "no queued export reply"))?
        })
    }

    fn mark_workspace_published<'a>(
        &'a self,
        req: MarkWorkspacePublishedReq,
    ) -> MarkPublishedFuture<'a> {
        Box::pin(async move {
            self.timeline.lock().unwrap().push("mark_published".to_owned());
            let tree = req.snapshot_tree_sha.clone();
            let generation = req.expected_generation.clone();
            let ws = req.expected_workspace_id.clone();
            self.mark_calls.lock().unwrap().push(req);
            match self.mark_replies.lock().unwrap().pop_front() {
                Some(reply) => reply,
                None => Ok(MarkWorkspacePublishedRes {
                    generation,
                    workspace_id: ws,
                    published_tree_sha: tree,
                }),
            }
        })
    }
}

#[derive(Clone, Copy)]
enum ApprovalMode {
    Missing,
    AutoApprove,
    Pending,
    Denied,
}

pub(super) struct PushTestHost {
    pub(super) inner: FakeHost,
    pin: Mutex<Option<ComputePin>>,
    compute_state: Mutex<ComputeState>,
    approval_mode: Mutex<ApprovalMode>,
    pub(super) approval_payloads: Mutex<Vec<Value>>,
    pub(super) github_calls: Mutex<Vec<Value>>,
    github_replies: Mutex<VecDeque<Result<Value, HostError>>>,
    pub(super) read_branch_calls: Mutex<Vec<Value>>,
    read_branch_replies: Mutex<VecDeque<Result<Value, HostError>>>,
    timeline: Mutex<Vec<String>>,
    fs_local_calls: AtomicUsize,
    projects_calls: AtomicUsize,
    state: Arc<RoomsState>,
}

impl PushTestHost {
    pub(super) fn new(state: Arc<RoomsState>) -> Self {
        Self {
            inner: FakeHost::default(),
            pin: Mutex::new(Some(ComputePin {
                session_id: String::new(),
                provider_id: "cf-container".to_owned(),
                service: "service.compute.cf".to_owned(),
                tier: ComputeTier::Container,
                generation: Some("gen-1".to_owned()),
            })),
            compute_state: Mutex::new(ComputeState::Awake),
            approval_mode: Mutex::new(ApprovalMode::AutoApprove),
            approval_payloads: Mutex::new(Vec::new()),
            github_calls: Mutex::new(Vec::new()),
            github_replies: Mutex::new(VecDeque::new()),
            read_branch_calls: Mutex::new(Vec::new()),
            read_branch_replies: Mutex::new(VecDeque::new()),
            timeline: Mutex::new(Vec::new()),
            fs_local_calls: AtomicUsize::new(0),
            projects_calls: AtomicUsize::new(0),
            state,
        }
    }

    pub(super) fn set_pin_generation(&self, generation: &str) {
        if let Some(pin) = self.pin.lock().unwrap().as_mut() {
            pin.generation = Some(generation.to_owned());
        }
    }

    pub(super) fn queue_commit_ok(&self, commit_sha: &str, tree_sha: &str, parent_sha: &str) {
        self.github_replies.lock().unwrap().push_back(Ok(json!({
            "commit_sha": commit_sha,
            "tree_sha": tree_sha,
            "parent_sha": parent_sha,
        })));
    }

    pub(super) fn queue_commit_err(&self, code: &str, msg: &str) {
        self.github_replies
            .lock()
            .unwrap()
            .push_back(Err(HostError::new(code, msg)));
    }

    pub(super) fn queue_read_branch_ok(&self, val: Value) {
        self.read_branch_replies.lock().unwrap().push_back(Ok(val));
    }

    pub(super) fn queue_read_branch_err(&self, code: &str, msg: &str) {
        self.read_branch_replies
            .lock()
            .unwrap()
            .push_back(Err(HostError::new(code, msg)));
    }

    pub(super) fn set_pending_approval(&self) {
        *self.approval_mode.lock().unwrap() = ApprovalMode::Pending;
    }

    fn handle_compute(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
        match method {
            "get_session_compute" => {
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
            "status" => encode(&ComputeStatus {
                session_id: sid,
                runtime_id: "cf-container".to_owned(),
                state: *self.compute_state.lock().unwrap(),
                ..ComputeStatus::default()
            }),
            _ => Ok(Value::Null),
        }
    }
}

impl Host for PushTestHost {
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
                (services::COMPUTE, "get_session_compute" | "status") => {
                    self.handle_compute(method, input)
                }
                (services::GITHUB, "commit_files") => {
                    self.timeline.lock().unwrap().push("commit_files".to_owned());
                    self.github_calls.lock().unwrap().push(input);
                    self.github_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .ok_or_else(|| HostError::new("no_reply", "no queued github reply"))?
                }
                (services::GITHUB, "read_branch") => {
                    self.read_branch_calls.lock().unwrap().push(input.clone());
                    if let Some(reply) = self.read_branch_replies.lock().unwrap().pop_front() {
                        reply
                    } else {
                        let branch = input["branch"].as_str().unwrap_or("main");
                        Ok(json!({
                            "exists": true,
                            "branch": branch,
                            "commit_sha": SHA_PARENT_1,
                            "tree_sha": SHA_TREE_0,
                            "parents": [],
                        }))
                    }
                }
                _ => self.inner.call(service, method, input).await,
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if topic != TOPIC_APPROVAL_CHECK {
                return self.inner.emit_intercept(topic, data).await;
            }
            self.approval_payloads.lock().unwrap().push(data.clone());
            let mode = *self.approval_mode.lock().unwrap();
            match mode {
                ApprovalMode::Missing => Ok(data),
                ApprovalMode::Pending => Ok(json!({
                    "operation": { "id": "op_push_1", "state": "pending" }
                })),
                ApprovalMode::Denied => Ok(json!({
                    "operation": {
                        "id": "op_push_1",
                        "state": "denied",
                        "decision_reason": "owner denied"
                    }
                })),
                ApprovalMode::AutoApprove => {
                    let req = ExecuteApprovedReq {
                        op_id: "op_push_auto".to_owned(),
                        kind: data["kind"].as_str().unwrap_or_default().to_owned(),
                        room_id: data["room_id"].as_str().unwrap_or_default().to_owned(),
                        actor: decode(data["actor"].clone())?,
                        args: data["args"].clone(),
                        requested_by: data["plugin_id"].as_str().unwrap_or_default().to_owned(),
                    };
                    match crate::push::execute_approved(&self.state, self, req).await {
                        Ok(output) => Ok(json!({
                            "operation": {
                                "id": "op_push_auto",
                                "state": "done",
                                "result": { "ok": true, "output": output }
                            }
                        })),
                        Err(err) => Ok(json!({
                            "operation": {
                                "id": "op_push_auto",
                                "state": "failed",
                                "result": { "ok": false, "cause": err.code, "summary": err.message }
                            }
                        })),
                    }
                }
            }
        })
    }
}

pub(super) fn state_and_host() -> (Arc<RoomsState>, Arc<FakePushTransfer>, PushTestHost) {
    let transfer = Arc::new(FakePushTransfer::default());
    let state = Arc::new(
        RoomsState::new(RoomsConfig::default())
            .with_compute_export(Some(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>)),
    );
    let host = PushTestHost::new(Arc::clone(&state));
    (state, transfer, host)
}

pub(super) async fn setup_bound_room(
    state: &RoomsState,
    host: &PushTestHost,
    repo: &str,
    branch: &str,
) -> (String, String) {
    let created = setup_room(state, &host.inner).await;
    register_repo(
        state,
        host,
        RegisterRepoReq {
            room_id: created.room.id.clone(),
            repo: repo.to_owned(),
            pr_events: Some(false),
        },
    )
    .await
    .unwrap();
    let key = push_binding_key(&created.root_session.id, repo);
    let binding = CheckoutBinding {
        session_id: created.root_session.id.clone(),
        workspace_id: "ws-1".to_owned(),
        repo_subpath: repo.to_owned(),
        repo: repo.to_owned(),
        branch: branch.to_owned(),
        state: CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_1.to_owned(),
            expected_base_tree_sha: SHA_TREE_0.to_owned(),
            last_head_sha: Some(SHA_HEAD_0.to_owned()),
        },
    };
    crate::store::put_kv(host, NS_PUSH_BINDING, &key, &binding)
        .await
        .unwrap();
    (created.room.id, created.root_session.id)
}

pub(super) fn file_entry(path: &str, mode: &str, bytes: &[u8]) -> ExportedChangeEntry {
    ExportedChangeEntry::File {
        path: path.to_owned(),
        mode: mode.to_owned(),
        bytes_base64: STANDARD.encode(bytes),
        size_bytes: bytes.len(),
    }
}

pub(super) fn make_export(
    base_tree: &str,
    snapshot_tree: &str,
    head_sha: Option<&str>,
    subjects: &[&str],
    entries: Vec<ExportedChangeEntry>,
) -> ExportWorkspaceChangesRes {
    ExportWorkspaceChangesRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        base_tree_sha: base_tree.to_owned(),
        snapshot_tree_sha: snapshot_tree.to_owned(),
        head_sha: head_sha.map(str::to_owned),
        commit_subjects: subjects.iter().map(|s| (*s).to_owned()).collect(),
        entries,
    }
}

pub(super) async fn invoke_push(
    state: &RoomsState,
    host: &PushTestHost,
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
            tool_name: dyna_room::tools::PUSH_TOOL,
        },
        args,
    )
    .await
    .unwrap()
}

fn assert_first_commit_payload(commit: &Value, bin_bytes: &[u8]) {
    assert_eq!(commit["owner"], "acme");
    assert_eq!(commit["repo"], "demo");
    assert_eq!(commit["branch"], "feat-1");
    assert_eq!(commit["parent_sha"], SHA_PARENT_1);
    assert_eq!(commit["expected_tree_sha"], SHA_TREE_1);
    assert_eq!(commit["create_branch"], true);
    assert_eq!(commit["message"], "feat: first push");
    assert_eq!(commit["files"][0]["encoding"], "base64");
    assert_eq!(commit["files"][0]["content"], STANDARD.encode(bin_bytes));
    assert_eq!(commit["files"][0]["mode"], "100644");
    assert_eq!(commit["files"][1]["mode"], "100755");
    assert_eq!(commit["files"][2]["mode"], "120000");
    assert_eq!(commit["deleted_paths"], json!(["old/dead.txt"]));
}

#[tokio::test]
async fn multi_push_sequence_preserves_modes_and_advances_checkpoints() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "feat-1").await;
    let bin_bytes = vec![0x00, 0xFF, 0x10, 0x89, 0x50];
    let entries1 = vec![
        file_entry("bin/app.bin", "100644", &bin_bytes),
        file_entry("scripts/run.sh", "100755", b"#!/bin/sh\necho hi\n"),
        file_entry("link.txt", "120000", b"target.txt"),
        ExportedChangeEntry::Delete { path: "old/dead.txt".to_owned() },
    ];
    for _ in 0..2 {
        transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, Some(SHA_HEAD_1), &["feat: first push"], entries1.clone()));
    }
    host.queue_read_branch_ok(json!({
        "exists": false,
        "branch": "feat-1",
        "commit_sha": Value::Null,
        "tree_sha": Value::Null,
        "parents": [],
    }));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);

    let res1 = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "feat-1" })).await;
    assert!(res1.ok, "{} {}", res1.summary, res1.output);
    let body1: Value = serde_json::from_str(&res1.output).unwrap();
    assert_eq!(body1["status"], "pushed");
    assert_eq!(body1["commit_sha"], SHA_PARENT_2);
    assert!(body1.get("gc_pin_warning").is_none());
    assert_first_commit_payload(&host.github_calls.lock().unwrap()[0], &bin_bytes);
    assert_eq!(transfer.timeline.lock().unwrap().as_slice(), &["export", "export", "mark_published"]);
    assert_eq!(host.timeline.lock().unwrap().as_slice(), &["commit_files"]);

    for _ in 0..2 {
        transfer.queue_export(make_export(SHA_TREE_1, SHA_TREE_2, Some(SHA_HEAD_2), &[], vec![file_entry("README.md", "100644", b"updated\n")]));
    }
    transfer.queue_mark_err("sandbox_busy", "worker restarting");
    host.queue_commit_ok(SHA_PARENT_3, SHA_TREE_2, SHA_PARENT_2);

    let res2 = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "feat-1", "message": "docs: second push" })).await;
    assert!(res2.ok, "{} {}", res2.summary, res2.output);
    let body2: Value = serde_json::from_str(&res2.output).unwrap();
    assert_eq!(body2["commit_sha"], SHA_PARENT_3);
    assert!(body2["gc_pin_warning"].as_str().unwrap().contains("sandbox_busy"));
    let export2 = transfer.export_calls.lock().unwrap()[2].clone();
    assert_eq!(export2.base_tree_sha, SHA_TREE_1);
    assert_eq!(export2.base_commit_sha.as_deref(), Some(SHA_HEAD_1));
    assert_eq!(export2.repo_subpath.as_deref(), Some("acme/demo"));
    assert_eq!(host.github_calls.lock().unwrap()[1]["parent_sha"], SHA_PARENT_2);
    assert_eq!(host.fs_local_calls.load(Ordering::SeqCst), 0);
    assert_eq!(host.projects_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn deferred_approval_fails_with_stale_changes_when_workspace_mutates() {
    let (state, transfer, host) = state_and_host();
    *host.approval_mode.lock().unwrap() = ApprovalMode::Pending;
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        Some(SHA_HEAD_1),
        &["fix: approved tree"],
        vec![file_entry("src/lib.rs", "100644", b"approved-version")],
    ));
    let pending_res = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(pending_res.ok, "{} {}", pending_res.summary, pending_res.output);
    let body: Value = serde_json::from_str(&pending_res.output).unwrap();
    assert_eq!(body["status"], "pending_approval");
    assert_eq!(body["op_id"], "op_push_1");
    assert!(host.github_calls.lock().unwrap().is_empty());

    let submitted = host.approval_payloads.lock().unwrap()[0].clone();
    assert_eq!(submitted["kind"], PUSH_OP_KIND);
    assert_eq!(submitted["card"]["details"]["snapshot_tree_sha"], SHA_TREE_1);

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_2,
        Some(SHA_HEAD_2),
        &["mutated"],
        vec![file_entry("src/lib.rs", "100644", b"mutated-live-bytes")],
    ));
    let exec_req = ExecuteApprovedReq {
        op_id: "op_push_1".to_owned(),
        kind: PUSH_OP_KIND.to_owned(),
        room_id,
        actor: Principal::session(&sid),
        args: submitted["args"].clone(),
        requested_by: crate::manifest::ID.to_owned(),
    };
    let stale_err = crate::push::execute_approved(&state, &host, exec_req)
        .await
        .unwrap_err();
    assert_eq!(stale_err.code, "stale_changes");
    assert!(host.github_calls.lock().unwrap().is_empty());
    assert!(transfer.mark_calls.lock().unwrap().is_empty());
    let slot_count = host
        .inner
        .kv
        .lock()
        .unwrap()
        .keys()
        .filter(|(ns, _)| ns == NS_PUSH_SLOT)
        .count();
    assert_eq!(slot_count, 0);
}

#[tokio::test]
async fn denied_or_missing_ops_gate_never_commits_and_cleans_slot() {
    for mode in [ApprovalMode::Denied, ApprovalMode::Missing] {
        let (state, transfer, host) = state_and_host();
        *host.approval_mode.lock().unwrap() = mode;
        let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            None,
            &[],
            vec![file_entry("a.txt", "100644", b"hello")],
        ));
        let res = invoke_push(
            &state,
            &host,
            &room_id,
            &sid,
            json!({ "repo": "acme/demo", "branch": "main" }),
        )
        .await;
        assert!(!res.ok);
        assert!(host.github_calls.lock().unwrap().is_empty());
        assert!(transfer.mark_calls.lock().unwrap().is_empty());
        let slot_count = host
            .inner
            .kv
            .lock()
            .unwrap()
            .keys()
            .filter(|(ns, _)| ns == NS_PUSH_SLOT)
            .count();
        let expected_slots = usize::from(matches!(mode, ApprovalMode::Missing));
        assert_eq!(slot_count, expected_slots);
    }
}

#[tokio::test]
async fn fail_closed_on_unauthorized_unbound_changed_workspace_and_empty_delta() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    let unauth = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "other/repo", "branch": "main" }),
    )
    .await;
    assert!(!unauth.ok && unauth.summary.contains("repo_not_authorized"));

    let disallowed = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "other-branch" }),
    )
    .await;
    assert!(
        !disallowed.ok
            && disallowed.summary.contains("branch_not_allowed")
            && disallowed.output.contains("'main' or 'main-*'")
    );

    transfer.identity.lock().unwrap().workspace_id = "ws-2".to_owned();
    let ws_changed = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(
        !ws_changed.ok
            && ws_changed.summary.contains("checkout_unbound")
            && ws_changed.output.contains("ws-2")
            && ws_changed.output.contains("ws-1")
    );
    transfer.identity.lock().unwrap().workspace_id = "ws-1".to_owned();

    transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_0, Some(SHA_HEAD_0), &[], vec![]));
    let empty = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(empty.ok);
    let empty_body: Value = serde_json::from_str(&empty.output).unwrap();
    assert_eq!(empty_body["status"], "nothing_to_push");
    assert!(host.approval_payloads.lock().unwrap().is_empty());
    assert!(host.github_calls.lock().unwrap().is_empty());
    assert!(transfer.mark_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fail_closed_on_tree_mismatch_and_bad_receipt() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    for _ in 0..2 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            None,
            &[],
            vec![file_entry("a.txt", "100644", b"x")],
        ));
    }
    host.queue_commit_err("pre_publish_failed", "tree_mismatch: tree did not match");
    let mismatch = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(
        !mismatch.ok
            && mismatch.summary.contains("pre_publish_failed")
            && mismatch.output.contains("tree_mismatch")
            && mismatch.output.contains("nothing published, safe to retry")
    );
    assert!(transfer.mark_calls.lock().unwrap().is_empty());

    for _ in 0..2 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            None,
            &[],
            vec![file_entry("a.txt", "100644", b"x")],
        ));
    }
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_2, SHA_PARENT_1);
    let bad_receipt = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(!bad_receipt.ok && bad_receipt.summary.contains("published_unreconciled"));
    assert!(transfer.mark_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fail_closed_when_repo_revoked_before_execute_approved() {
    let (state, transfer, host) = state_and_host();
    *host.approval_mode.lock().unwrap() = ApprovalMode::Pending;
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;

    transfer.queue_export(make_export(
        SHA_TREE_0,
        SHA_TREE_1,
        None,
        &[],
        vec![file_entry("a.txt", "100644", b"x")],
    ));
    let _ = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    let submitted = host.approval_payloads.lock().unwrap().last().unwrap().clone();
    unregister_repo(
        &state,
        &host,
        UnregisterRepoReq {
            room_id: room_id.clone(),
            repo: "acme/demo".to_owned(),
        },
    )
    .await
    .unwrap();
    let revoked_err = crate::push::execute_approved(
        &state,
        &host,
        ExecuteApprovedReq {
            op_id: "op_revoked".to_owned(),
            kind: PUSH_OP_KIND.to_owned(),
            room_id,
            actor: Principal::session(&sid),
            args: submitted["args"].clone(),
            requested_by: crate::manifest::ID.to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(revoked_err.code, "repo_not_authorized");
    let binding_rows: Vec<_> = host
        .inner
        .kv
        .lock()
        .unwrap()
        .values()
        .filter_map(|v| serde_json::from_value::<CheckoutBinding>(v.clone()).ok())
        .collect();
    assert_eq!(
        binding_rows[0].state,
        CheckoutBindingState::Ready {
            github_parent_sha: SHA_PARENT_1.to_owned(),
            expected_base_tree_sha: SHA_TREE_0.to_owned(),
            last_head_sha: Some(SHA_HEAD_0.to_owned()),
        }
    );
}

#[derive(Default)]
pub(super) struct FakeKernelHydrate;

impl ComputeHydrateTransfer for FakeKernelHydrate {
    fn hydrate_repo<'a>(&'a self, req: HydrateComputeRepoReq) -> HydrateFuture<'a> {
        Box::pin(async move {
            Ok(HydrateComputeRepoRes {
                status: ComputeHydrateStatus::Hydrated,
                generation: req.expected_generation,
                workspace_id: req.expected_workspace_id,
                repo_subpath: req.repo_subpath,
                branch: req.branch,
                head_sha: SHA_HEAD_0.to_owned(),
                tree_sha: req.expected_tree_sha,
            })
        })
    }

    fn probe_repo<'a>(&'a self, req: ProbeComputeRepoReq) -> ProbeFuture<'a> {
        Box::pin(async move {
            Ok(ProbeComputeRepoRes {
                generation: req.expected_generation,
                workspace_id: req.expected_workspace_id,
                state: ComputeCheckoutProbeState::Absent,
            })
        })
    }
}

pub(super) async fn emit_compute_ready(kernel: &Kernel, session_id: &str) {
    let ready = ComputeReady {
        session_id: session_id.to_owned(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cf".to_owned(),
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
    };
    kernel
        .emit(TOPIC_COMPUTE_READY, Payload::json(&ready).unwrap())
        .await
        .unwrap();
}

pub(super) struct KernelStubServices {
    pub(super) kv: Mutex<BTreeMap<(String, String), Value>>,
    pub(super) fail_put_ns: Mutex<Option<String>>,
    logs: Mutex<BTreeMap<String, Vec<LogEntry>>>,
    sessions: Mutex<BTreeMap<String, nacho_contracts::session::SessionMeta>>,
    pub(super) github_calls: Mutex<Vec<Value>>,
}

impl Default for KernelStubServices {
    fn default() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            fail_put_ns: Mutex::new(None),
            logs: Mutex::new(BTreeMap::new()),
            sessions: Mutex::new(BTreeMap::new()),
            github_calls: Mutex::new(Vec::new()),
        }
    }
}

impl KernelStubServices {
    fn handle_storage(&self, method: &str, val: Value) -> Result<Value, KernelError> {
        let out = match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(val).unwrap();
                let found = self.kv.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                serde_json::to_value(KvGetRes { value: found }).unwrap()
            }
            "kv_put" => {
                let req: KvPutReq = serde_json::from_value(val).unwrap();
                if self.fail_put_ns.lock().unwrap().as_deref() == Some(req.namespace.as_str()) {
                    return Err(KernelError::plugin("storage_error", "simulated kv_put failure"));
                }
                self.kv.lock().unwrap().insert((req.namespace, req.key), req.value);
                Value::Null
            }
            "kv_delete" => {
                let req: KvDeleteReq = serde_json::from_value(val).unwrap();
                self.kv.lock().unwrap().remove(&(req.namespace, req.key));
                Value::Null
            }
            "kv_list" => {
                let req: KvListReq = serde_json::from_value(val).unwrap();
                let entries = self
                    .kv
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
                    .map(|((_, k), v)| KvEntry {
                        key: k.clone(),
                        value: v.clone(),
                    })
                    .collect();
                serde_json::to_value(KvListRes { entries }).unwrap()
            }
            "log_append" => {
                let req: LogAppendReq = serde_json::from_value(val).unwrap();
                let mut logs = self.logs.lock().unwrap();
                let stream = logs.entry(req.stream).or_default();
                let seq = stream.len() as u64 + 1;
                stream.push(LogEntry { seq, data: req.data });
                serde_json::to_value(LogAppendRes { seq }).unwrap()
            }
            "log_read" => {
                let req: LogReadReq = serde_json::from_value(val).unwrap();
                let logs = self.logs.lock().unwrap();
                let entries = logs
                    .get(&req.stream)
                    .into_iter()
                    .flatten()
                    .filter(|e| e.seq > req.after_seq)
                    .cloned()
                    .collect();
                serde_json::to_value(LogReadRes { entries }).unwrap()
            }
            _ => Value::Null,
        };
        Ok(out)
    }

    fn handle_session(&self, method: &str, val: Value) -> Value {
        match method {
            "create_session" => {
                let req: nacho_contracts::session::CreateSessionReq =
                    serde_json::from_value(val).unwrap();
                let meta = nacho_contracts::session::SessionMeta {
                    id: req.id.clone(),
                    title: req.title,
                    parent_session_id: None,
                    forked_from_seq: None,
                    kind: nacho_contracts::session::SessionKind::Thread,
                };
                self.sessions.lock().unwrap().insert(req.id, meta.clone());
                serde_json::to_value(meta).unwrap()
            }
            "create_child_session" => {
                let req: nacho_contracts::session::CreateChildSessionReq =
                    serde_json::from_value(val).unwrap();
                let meta = nacho_contracts::session::SessionMeta {
                    id: req.id.clone(),
                    title: req.title,
                    parent_session_id: Some(req.parent_session_id),
                    forked_from_seq: None,
                    kind: nacho_contracts::session::SessionKind::Subagent,
                };
                self.sessions.lock().unwrap().insert(req.id, meta.clone());
                serde_json::to_value(meta).unwrap()
            }
            "list_sessions" => {
                let sessions = self.sessions.lock().unwrap().values().cloned().collect();
                serde_json::to_value(nacho_contracts::session::ListSessionsRes { sessions })
                    .unwrap()
            }
            "get_session" => {
                let req: nacho_contracts::session::GetSessionReq =
                    serde_json::from_value(val).unwrap();
                let session = self.sessions.lock().unwrap().get(&req.id).cloned();
                serde_json::to_value(nacho_contracts::session::GetSessionRes { session }).unwrap()
            }
            _ => Value::Null,
        }
    }

    fn handle_compute(&self, method: &str, val: Value) -> Value {
        let sid = val["session_id"].as_str().unwrap_or_default().to_owned();
        match method {
            "get_session_compute" => serde_json::to_value(SessionComputeRes {
                session_id: sid.clone(),
                override_provider_id: None,
                pin: Some(ComputePin {
                    session_id: sid,
                    provider_id: "cf-container".to_owned(),
                    service: "service.compute.cf".to_owned(),
                    tier: ComputeTier::Container,
                    generation: Some("gen-1".to_owned()),
                }),
            })
            .unwrap(),
            "status" => serde_json::to_value(ComputeStatus {
                session_id: sid,
                runtime_id: "cf-container".to_owned(),
                state: ComputeState::Awake,
                ..ComputeStatus::default()
            })
            .unwrap(),
            _ => Value::Null,
        }
    }
    fn handle_github(&self, method: &str, val: Value) -> Value {
        match method {
            "status" => serde_json::to_value(GithubStatusRes {
                connected: true,
                account: Some("test-bot".to_owned()),
                auth_mode: Some(GithubAuthMode::Token),
                app_id: None,
                installation_id: None,
                api_base: "https://api.github.com".to_owned(),
            })
            .unwrap(),
            "get_credential" => serde_json::to_value(AccountCredentialRes {
                scheme: "Bearer".to_owned(),
                token: "test-token".to_owned(),
                allowed_hosts: vec!["api.github.com".to_owned()],
                identity: Some("test-bot".to_owned()),
            })
            .unwrap(),
            "read_branch" => match val.get("branch").and_then(Value::as_str) {
                None | Some("main") => json!({
                    "exists": true,
                    "branch": "main",
                    "commit_sha": SHA_PARENT_1,
                    "tree_sha": SHA_TREE_0,
                    "parents": [],
                }),
                Some(branch) => json!({
                    "exists": false,
                    "branch": branch,
                    "commit_sha": Value::Null,
                    "tree_sha": Value::Null,
                    "parents": [],
                }),
            },
            "commit_files" => {
                self.github_calls.lock().unwrap().push(val.clone());
                json!({
                    "commit_sha": SHA_PARENT_2,
                    "tree_sha": val["expected_tree_sha"],
                    "parent_sha": val["parent_sha"],
                })
            }
            _ => Value::Null,
        }
    }
}

impl PluginInstance for KernelStubServices {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.push.stubs".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![
                services::STORAGE.to_owned(),
                services::SESSION.to_owned(),
                services::COMPUTE.to_owned(),
                services::GITHUB.to_owned(),
                services::RUNTIMES.to_owned(),
            ],
            requires: vec![],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for svc in self.describe().provides {
                let _ = ctx.provide_service(&svc)?;
            }
            let _ = ctx.intercept(crate::manifest::TOPIC_PROFILES_LOOKUP, 0)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let val: Value = if input.body.is_empty() {
                Value::Null
            } else {
                input.parse_json()?
            };
            let out = match (service, method) {
                (services::STORAGE, _) => self.handle_storage(method, val)?,
                (services::SESSION, _) => self.handle_session(method, val),
                (services::COMPUTE, _) => self.handle_compute(method, val),
                (services::RUNTIMES, "list") => json!({
                    "runtimes": [{
                        "id": "local",
                        "plugin_id": "nacho.runtime.local",
                        "service": "service.runtime.local",
                        "label": "Local",
                        "icon": "laptop",
                        "description": "test",
                        "readiness": "ready"
                    }],
                    "default_runtime_id": "local"
                }),
                (services::GITHUB, _) => self.handle_github(method, val),
                _ => Value::Null,
            };
            Payload::json(&out)
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<nacho_kernel::InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == crate::manifest::TOPIC_PROFILES_LOOKUP {
                let req: Value = data.parse_json()?;
                let reply = json!({ "profile": { "name": req["name"] } });
                return Ok(nacho_kernel::InterceptOutcome::Halt(Payload::json(&reply)?));
            }
            Ok(nacho_kernel::InterceptOutcome::Pass(data))
        })
    }
}

async fn boot_push_kernel() -> (Kernel, Arc<KernelStubServices>, Arc<FakePushTransfer>, String) {
    let kernel = Kernel::new();
    let stubs = Arc::new(KernelStubServices::default());
    let transfer = Arc::new(FakePushTransfer::default());
    let rooms = Arc::new(
        crate::DynaRoomsNativePlugin::new()
            .with_compute_export(Arc::clone(&transfer) as Arc<dyn ComputeExportTransfer>)
            .with_compute_hydrate(Arc::new(FakeKernelHydrate)),
    );
    for plugin in [
        Arc::clone(&stubs) as Arc<dyn PluginInstance>,
        Arc::new(ToolsCoreNativePlugin::new()),
        Arc::clone(&rooms) as Arc<dyn PluginInstance>,
        Arc::new(DynaOpsNativePlugin::new()),
    ] {
        kernel.register_plugin(plugin, Payload::empty()).await.unwrap();
    }
    let created: CreateRoomRes = kernel
        .call_service(
            SERVICE,
            "create_room",
            Payload::json(&json!({ "name": "dev", "root_profile": "neon" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    kernel
        .call_service(
            SERVICE,
            "register_repo",
            Payload::json(&json!({ "room_id": created.room.id, "repo": "acme/demo" })).unwrap(),
        )
        .await
        .unwrap();
    emit_compute_ready(&kernel, &created.root_session.id).await;
    (kernel, stubs, transfer, created.root_session.id)
}

#[tokio::test]
async fn real_tools_invoke_uses_caller_session_identity_and_dyna_ops() {
    let (kernel, stubs, transfer, root_id) = boot_push_kernel().await;
    let spoofed: InvokeToolRes = kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: root_id.clone(),
                tool_name: dyna_room::tools::PUSH_TOOL.to_owned(),
                arguments: json!({
                    "repo": "acme/demo",
                    "branch": "root",
                    "session_id": "forged-session"
                }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(!spoofed.ok);
    assert!(stubs.github_calls.lock().unwrap().is_empty());

    for _ in 0..2 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: via service.tools"],
            vec![file_entry("hello.txt", "100644", b"world")],
        ));
    }
    let ok_res: InvokeToolRes = kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: root_id.clone(),
                tool_name: dyna_room::tools::PUSH_TOOL.to_owned(),
                arguments: json!({ "repo": "acme/demo", "branch": "root" }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(ok_res.ok, "{} {}", ok_res.summary, ok_res.output);
    let body: Value = serde_json::from_str(&ok_res.output).unwrap();
    assert_eq!(body["status"], "pushed");
    assert_eq!(body["commit_sha"], SHA_PARENT_2);
    assert_eq!(transfer.export_calls.lock().unwrap()[0].session_id, root_id);
    assert_eq!(stubs.github_calls.lock().unwrap().len(), 1);
}

#[test]
fn summarize_paths_separates_changed_and_deleted_literally() {
    let entries = vec![
        file_entry("src/a.rs", "100644", b"a"),
        file_entry("deleted: notes.txt", "100644", b"n"),
        ExportedChangeEntry::Delete {
            path: "src/old.rs".to_owned(),
        },
    ];
    let summary = crate::push_store::summarize_paths(&entries);
    assert_eq!(summary.paths, vec!["src/a.rs", "deleted: notes.txt"]);
    assert_eq!(summary.deleted, vec!["src/old.rs"]);
    assert_eq!(summary.omitted, 0);
}

#[tokio::test]
async fn push_card_caps_paths_at_twenty_literal_names_and_notes_omission_in_body() {
    let (state, transfer, host) = state_and_host();
    *host.approval_mode.lock().unwrap() = ApprovalMode::Pending;
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    let entries: Vec<ExportedChangeEntry> = (0..21)
        .map(|i| file_entry(&format!("src/f{i:02}.rs"), "100644", b"x"))
        .collect();
    transfer.queue_export(make_export(SHA_TREE_0, SHA_TREE_1, None, &[], entries));

    let res = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(res.ok, "{} {}", res.summary, res.output);
    let payloads = host.approval_payloads.lock().unwrap();
    let card = &payloads[0]["card"];
    let paths = card["details"]["paths"].as_array().unwrap();
    assert_eq!(paths.len(), 20);
    assert!(paths.iter().all(|p| !p.as_str().unwrap().contains("more")));
    assert!(card["body"].as_str().unwrap().contains("+1 more omitted"));
}

#[tokio::test]
async fn push_refuses_pre_publish_tip_404_and_retry_succeeds() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "feat-race").await;
    for _ in 0..4 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: initial push"],
            vec![file_entry("a.txt", "100644", b"x")],
        ));
    }
    host.queue_read_branch_ok(json!({
        "exists": true, "branch": "feat-race",
        "commit_sha": SHA_PARENT_1, "tree_sha": SHA_TREE_0, "parents": [],
    }));
    host.queue_commit_err(
        "pre_publish_failed",
        "github_http_error: GitHub API https://api.github.com/repos/acme/demo/git/ref/heads/feat-race returned 404: Not Found",
    );
    let args = json!({ "repo": "acme/demo", "branch": "feat-race" });
    let first = invoke_push(&state, &host, &room_id, &sid, args.clone()).await;
    assert!(
        !first.ok
            && first.summary.contains("pre_publish_failed")
            && first.output.contains("nothing published, safe to retry")
            && first.output.contains("404")
    );
    assert!(!first.summary.contains("published_unreconciled"));
    let binding_key = crate::hydrate::push_binding_key(&sid, "acme/demo");
    assert!(
        crate::store::get_kv::<_, Value>(&host, crate::push::NS_PUSH_INFLIGHT, &binding_key)
            .await
            .unwrap()
            .is_none()
    );
    assert!(crate::push::list_slots(&host, "").await.unwrap().is_empty());

    host.queue_read_branch_ok(json!({
        "exists": false, "branch": "feat-race",
        "commit_sha": Value::Null, "tree_sha": Value::Null, "parents": [],
    }));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let retry = invoke_push(&state, &host, &room_id, &sid, args).await;
    assert!(retry.ok, "{} {}", retry.summary, retry.output);
    let body: Value = serde_json::from_str(&retry.output).unwrap();
    assert_eq!(body["status"], "pushed");
    let github_calls = host.github_calls.lock().unwrap();
    assert_eq!(github_calls.len(), 2);
    assert_eq!(github_calls[0]["create_branch"], false);
    assert_eq!(github_calls[1]["create_branch"], true);
}

#[tokio::test]
async fn push_generic_write_error_stays_published_unreconciled() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    for _ in 0..2 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            None,
            &[],
            vec![file_entry("a.txt", "100644", b"x")],
        ));
    }
    host.queue_commit_err(
        "github_http_error",
        "GitHub API https://api.github.com/repos/acme/demo/git/refs/heads/main returned 500: Internal Server Error",
    );
    let res = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "main" }),
    )
    .await;
    assert!(!res.ok);
    assert!(
        res.summary.contains("published_unreconciled"),
        "expected published_unreconciled, got: {}",
        res.summary
    );
    let branch_key = crate::push::push_branch_key(&sid, "acme/demo", "main");
    assert!(
        crate::store::get_kv::<_, Value>(&host, crate::push::NS_PUSH_INFLIGHT, &branch_key)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn push_refuses_invalid_git_branch_refs_and_unknown_create_branch_field() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "main").await;
    for bad in ["release/v1..2", "topic.lock", "feat/.hidden", "feat/a@{b}", "@"] {
        let res = invoke_push(
            &state,
            &host,
            &room_id,
            &sid,
            json!({ "repo": "acme/demo", "branch": bad }),
        )
        .await;
        assert!(!res.ok, "branch `{bad}` should be refused");
        assert!(res.summary.contains("invalid_branch"), "got: {}", res.summary);
    }
    let unknown_field = crate::tools::invoke_tool_for_session(
        &state,
        &host,
        crate::tools::ToolTarget {
            room_id: &room_id,
            session_id: &sid,
            tool_name: dyna_room::tools::PUSH_TOOL,
        },
        json!({ "repo": "acme/demo", "branch": "main", "create_branch": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(unknown_field.code, "deserialize");
    assert!(transfer.export_calls.lock().unwrap().is_empty());
    assert!(host.github_calls.lock().unwrap().is_empty());
    assert!(crate::push_store::validate_branch("feat/a#b%c").is_ok());
}

#[tokio::test]
async fn root_session_pushes_topic_branch_and_rejects_outside_branches() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "root").await;
    for bad in ["main", "other-1", "rooty", "root-"] {
        let res = invoke_push(
            &state,
            &host,
            &room_id,
            &sid,
            json!({ "repo": "acme/demo", "branch": bad }),
        )
        .await;
        assert!(
            !res.ok
                && res.summary.contains("branch_not_allowed")
                && res.output.contains("'root' or 'root-*'"),
            "branch `{bad}` got: {} / {}",
            res.summary,
            res.output
        );
    }

    for _ in 0..2 {
        transfer.queue_export(make_export(
            SHA_TREE_0,
            SHA_TREE_1,
            Some(SHA_HEAD_1),
            &["feat: topic probe"],
            vec![file_entry("probe.txt", "100644", b"ok")],
        ));
    }
    host.queue_read_branch_ok(json!({
        "exists": false, "branch": "root-dogfood-probe-50",
        "commit_sha": Value::Null, "tree_sha": Value::Null, "parents": [],
    }));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);

    let res = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "root-dogfood-probe-50" }),
    )
    .await;
    assert!(res.ok, "{} {}", res.summary, res.output);
    let commit = host.github_calls.lock().unwrap()[0].clone();
    assert_eq!(commit["branch"], "root-dogfood-probe-50");
    assert_eq!(commit["create_branch"], true);
    assert_eq!(commit["parent_sha"], SHA_PARENT_1);
    let bkey = crate::push::push_branch_key(&sid, "acme/demo", "root-dogfood-probe-50");
    let bstate: crate::push::BranchPushState =
        crate::store::get_kv(&host, crate::push::NS_PUSH_BRANCH, &bkey)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(bstate.commit_sha, SHA_PARENT_2);
    assert_eq!(bstate.tree_sha, SHA_TREE_1);
}

#[tokio::test]
async fn two_topic_branches_pushed_in_turn_from_one_checkout() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "root").await;
    for (base_t, snap_t, head, path, bytes) in [
        (SHA_TREE_0, SHA_TREE_1, SHA_HEAD_1, "a.txt", b"a".as_slice()),
        (SHA_TREE_0, SHA_TREE_2, SHA_HEAD_2, "b.txt", b"b".as_slice()),
        (SHA_TREE_1, SHA_TREE_2, SHA_HEAD_2, "a.txt", b"a2".as_slice()),
    ] {
        for _ in 0..2 {
            transfer.queue_export(make_export(
                base_t,
                snap_t,
                Some(head),
                &["feat: topic"],
                vec![file_entry(path, "100644", bytes)],
            ));
        }
    }
    host.queue_read_branch_ok(json!({
        "exists": false, "branch": "root-topic-a",
        "commit_sha": Value::Null, "tree_sha": Value::Null, "parents": [],
    }));
    host.queue_commit_ok(SHA_PARENT_2, SHA_TREE_1, SHA_PARENT_1);
    let push_a1 = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "root-topic-a" })).await;
    assert!(push_a1.ok, "{} {}", push_a1.summary, push_a1.output);

    host.queue_read_branch_ok(json!({
        "exists": false, "branch": "root-topic-b",
        "commit_sha": Value::Null, "tree_sha": Value::Null, "parents": [],
    }));
    host.queue_commit_ok(SHA_PARENT_3, SHA_TREE_2, SHA_PARENT_1);
    let push_b1 = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "root-topic-b" })).await;
    assert!(push_b1.ok, "{} {}", push_b1.summary, push_b1.output);

    host.queue_read_branch_ok(json!({
        "exists": true, "branch": "root-topic-a",
        "commit_sha": SHA_PARENT_2, "tree_sha": SHA_TREE_1, "parents": [SHA_PARENT_1],
    }));
    host.queue_commit_ok(SHA_PARENT_3, SHA_TREE_2, SHA_PARENT_2);
    let push_a2 = invoke_push(&state, &host, &room_id, &sid, json!({ "repo": "acme/demo", "branch": "root-topic-a" })).await;
    assert!(push_a2.ok, "{} {}", push_a2.summary, push_a2.output);

    let calls = host.github_calls.lock().unwrap();
    assert_eq!(calls[0]["parent_sha"], SHA_PARENT_1);
    assert_eq!(calls[1]["parent_sha"], SHA_PARENT_1);
    assert_eq!(calls[2]["parent_sha"], SHA_PARENT_2);
    assert_eq!(calls[2]["create_branch"], false);
    let marks = transfer.mark_calls.lock().unwrap();
    assert_eq!(marks[0].branch.as_deref(), Some("root-topic-a"));
    assert_eq!(marks[1].branch.as_deref(), Some("root-topic-b"));
    assert_eq!(marks[2].branch.as_deref(), Some("root-topic-a"));
}

#[tokio::test]
async fn unseen_existing_topic_refused_with_zero_compute_calls() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "root").await;
    host.queue_read_branch_ok(json!({
        "exists": true, "branch": "root-existing",
        "commit_sha": SHA_PARENT_2, "tree_sha": SHA_TREE_1, "parents": [SHA_PARENT_1],
    }));

    let res = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "root-existing" }),
    )
    .await;
    assert!(!res.ok && res.summary.contains("branch_not_owned"));
    assert!(res
        .output
        .contains("pick a new root-<topic> name; this checkout cannot continue a branch it didn't push"));
    assert!(transfer.export_calls.lock().unwrap().is_empty());
    assert!(host.github_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn legacy_inflight_surviving_failed_reconcile_blocks_push() {
    let (state, transfer, host) = state_and_host();
    let (room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "root").await;
    let legacy_key = crate::hydrate::push_binding_key(&sid, "acme/demo");
    let inflight = crate::push::PushInFlight {
        nonce: "push_legacy".to_owned(),
        room_id: room_id.clone(),
        session_id: sid.clone(),
        provider_id: "cf".to_owned(),
        service: "service.runtime.cloudflare".to_owned(),
        workspace_id: "ws-1".to_owned(),
        generation: "gen-1".to_owned(),
        repo_subpath: Some("acme/demo".to_owned()),
        repo: "acme/demo".to_owned(),
        branch: "root".to_owned(),
        create_branch: false,
        parent_sha: SHA_PARENT_1.to_owned(),
        expected_tree_sha: SHA_TREE_1.to_owned(),
        head_sha: Some(SHA_HEAD_1.to_owned()),
        files_committed: 1,
        files_deleted: 0,
        state: crate::push::InFlightState::InFlight,
    };
    crate::store::put_kv(&host, crate::push::NS_PUSH_INFLIGHT, &legacy_key, &inflight)
        .await
        .unwrap();
    host.queue_read_branch_err("rate_limited", "github 429");
    let _ = crate::wake::reconcile_startup(&state, &host).await.unwrap();

    let blocked = invoke_push(
        &state,
        &host,
        &room_id,
        &sid,
        json!({ "repo": "acme/demo", "branch": "root-topic-a" }),
    )
    .await;
    assert!(!blocked.ok && blocked.summary.contains("published_unreconciled"));
    assert!(transfer.export_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn session_close_sweeps_sibling_branch_states_without_binding() {
    let (state, _transfer, host) = state_and_host();
    let (_room_id, sid) = setup_bound_room(&state, &host, "acme/demo", "root").await;
    let binding_key = crate::hydrate::push_binding_key(&sid, "acme/demo");
    crate::store::del_kv(&host, crate::hydrate::NS_PUSH_BINDING, &binding_key)
        .await
        .unwrap();
    let key_a = crate::push::push_branch_key(&sid, "acme/demo", "root-topic-a");
    let key_b = crate::push::push_branch_key(&sid, "acme/demo", "root-topic-b");
    let key_c = crate::push::push_branch_key(&sid, "acme/demo", "root-topic-c");
    let bstate = crate::push::BranchPushState {
        commit_sha: SHA_PARENT_2.to_owned(),
        tree_sha: SHA_TREE_1.to_owned(),
        last_head_sha: Some(SHA_HEAD_1.to_owned()),
    };
    for key in [&key_a, &key_b, &key_c] {
        crate::store::put_kv(&host, crate::push::NS_PUSH_BRANCH, key, &bstate)
            .await
            .unwrap();
    }
    crate::store::put_kv(&host, crate::push::NS_PUSH_INFLIGHT, &key_c, &json!({"pending": true}))
        .await
        .unwrap();

    let failed = crate::hydrate::on_sessions_closed(&state, &host, std::slice::from_ref(&sid)).await;
    assert!(failed.is_empty());
    assert!(crate::store::get_kv::<_, Value>(&host, crate::push::NS_PUSH_BRANCH, &key_a).await.unwrap().is_none());
    assert!(crate::store::get_kv::<_, Value>(&host, crate::push::NS_PUSH_BRANCH, &key_b).await.unwrap().is_none());
    assert!(crate::store::get_kv::<_, Value>(&host, crate::push::NS_PUSH_BRANCH, &key_c).await.unwrap().is_some());
    assert!(crate::store::get_kv::<_, Value>(&host, crate::push::NS_PUSH_INFLIGHT, &key_c).await.unwrap().is_some());
}
