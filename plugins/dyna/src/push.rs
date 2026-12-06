use dyna_room::repo::split_repo;
use dyna_room::types::Principal;
use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::attachments::{
    ComputeExportTransfer, ExportWorkspaceChangesReq, ExportWorkspaceChangesRes,
    ExportedChangeEntry, MarkWorkspacePublishedReq, WorkspaceIdentityReq,
};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::hydrate::{
    CheckoutBinding, CheckoutBindingState, NS_PUSH_BINDING, checkout_gate_key, push_binding_key,
    read_branch, session_is_closed,
};
use crate::manifest::{ID, SERVICE, TOPIC_APPROVAL_CHECK};
use crate::ops::{self, ExecuteApprovedReq};
pub(crate) use crate::push_store::{
    DEFAULT_PENDING_TTL_MS, InFlightState, MAX_PUSH_ENTRIES, MAX_PUSH_FILE_BYTES,
    MAX_PUSH_TOTAL_BYTES, NS_PUSH_INFLIGHT, NS_PUSH_PENDING, PendingPush, PendingStoreOutcome,
    PushInFlight, ReadyBinding, cleanup_op_pending, cleanup_session_pending, compute_pending_id,
    count_entries, delete_pending, ensure_pending_stored, is_hex_sha, is_pre_publish_error,
    load_binding_for_reconcile, load_ready_binding, resolve_commit_message, summarize_paths,
    sweep_expired_pending, update_pending_meta, validate_branch, validate_exported_entries,
    validate_hex_sha, validate_repo,
};
use crate::store;

pub(crate) const PUSH_OP_KIND: &str = "github.push";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PushToolReq {
    pub repo: String,
    pub branch: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub create_branch: bool,
}

#[derive(Debug, Deserialize)]
struct ApprovedPushArgs {
    pending_id: String,
}

#[derive(Debug, Deserialize)]
struct CommitFilesReceipt {
    #[serde(default)]
    commit_sha: String,
    #[serde(default)]
    tree_sha: String,
    #[serde(default)]
    parent_sha: String,
}

#[derive(Debug, Serialize)]
struct PushSuccessRes {
    ok: bool,
    status: &'static str,
    repo: String,
    branch: String,
    commit_sha: String,
    tree_sha: String,
    parent_sha: String,
    files_committed: usize,
    files_deleted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gc_pin_warning: Option<String>,
}

#[derive(Clone, Copy)]
struct PublishTarget<'a> {
    session_id: &'a str,
    key: &'a str,
    status: &'static str,
}

struct LiveComputeSession<'a> {
    transfer: &'a dyn ComputeExportTransfer,
    provider_id: String,
    service: String,
    generation: String,
    workspace_id: String,
}

pub(crate) async fn on_op_decided<H: Host + ?Sized>(host: &H, event: Value) {
    let state = event.get("state").and_then(Value::as_str);
    if !matches!(state, Some("denied" | "withdrawn" | "expired")) {
        return;
    }
    if let Some(op_id) = event.get("op_id").and_then(Value::as_str) {
        cleanup_op_pending(host, op_id).await;
    }
}

pub(crate) async fn push_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    req: PushToolReq,
) -> Result<Value, HostError> {
    validate_repo(&req.repo)?;
    validate_branch(&req.branch)?;
    require_room_repo(host, room_id, &req.repo).await?;
    if let Some(reconciled) =
        check_inflight_locked(state, host, session_id, &req.repo, &req.branch).await?
    {
        return Ok(reconciled);
    }
    let live = resolve_live_compute(state, host, session_id).await?;
    let ready = load_ready_binding(host, session_id, &live.workspace_id, &req.repo, &req.branch).await?;
    let exported = export_changes(&live, session_id, &ready).await?;
    if exported.entries.is_empty() {
        return Ok(json!({
            "ok": true,
            "status": "nothing_to_push",
            "repo": ready.binding.repo,
            "branch": req.branch,
        }));
    }
    sweep_expired_pending(host).await;
    let pending = freeze_pending_push(
        (host.now_ms(), room_id, session_id),
        &live,
        &ready,
        &req,
        exported,
    )?;
    match reserve_pending_slot(state, host, &pending).await? {
        PendingStoreOutcome::ReusedExisting { op_id } => Ok(json!({
            "ok": true,
            "status": "pending_approval",
            "op_id": op_id,
        })),
        PendingStoreOutcome::ConflictExisting { existing_id } => Err(HostError::new(
            "push_pending",
            format!(
                "a push approval ({existing_id}) is already pending for {}:{}",
                pending.repo, pending.branch
            ),
        )),
        PendingStoreOutcome::Created => submit_push_approval(host, &pending).await,
    }
}

async fn reserve_pending_slot<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    pending: &PendingPush,
) -> Result<PendingStoreOutcome, HostError> {
    let gate_key = checkout_gate_key(&pending.session_id, &pending.repo);
    let _hold = state.gate(&gate_key).hold_owned().await;
    ensure_pending_stored(host, pending).await
}

pub(crate) async fn execute_approved<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: ExecuteApprovedReq,
) -> Result<Value, HostError> {
    if req.requested_by != ID {
        return Err(HostError::new(
            "forbidden",
            format!("execute_approved requested_by '{}' is not '{ID}'", req.requested_by),
        ));
    }
    let args: ApprovedPushArgs = decode(req.args)?;
    let pending = store::get_kv::<_, PendingPush>(host, NS_PUSH_PENDING, &args.pending_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "pending push payload not found"))?;
    if pending.room_id != req.room_id
        || req.actor.session_id() != Some(pending.session_id.as_str())
    {
        return Err(HostError::new(
            "forbidden",
            "approved push does not match the original room or session",
        ));
    }
    let gate_key = checkout_gate_key(&pending.session_id, &pending.repo);
    let _hold = state.gate(&gate_key).hold_owned().await;
    let outcome = run_frozen_push(state, host, &pending).await;
    if outcome.is_err() {
        delete_pending(host, &pending.pending_id).await;
    }
    outcome
}

pub(crate) async fn check_inflight_locked<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
    repo: &str,
    branch: &str,
) -> Result<Option<Value>, HostError> {
    let gate_key = checkout_gate_key(session_id, repo);
    let _hold = state.gate(&gate_key).hold_owned().await;
    let key = push_binding_key(session_id, repo);
    let Some(inflight) = store::get_kv::<_, PushInFlight>(host, NS_PUSH_INFLIGHT, &key).await?
    else {
        return Ok(None);
    };
    let binding = load_binding_for_reconcile(host, session_id, repo, branch).await?;
    let target = PublishTarget {
        session_id,
        key: &key,
        status: "reconciled_prior_push",
    };
    reconcile_inflight(state, host, target, binding, inflight).await
}

async fn reconcile_inflight<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    target: PublishTarget<'_>,
    binding: CheckoutBinding,
    inflight: PushInFlight,
) -> Result<Option<Value>, HostError> {
    match inflight.state.clone() {
        InFlightState::InFlight => {
            reconcile_in_flight_via_github(state, host, target, binding, inflight).await
        }
        InFlightState::VerifiedReceipt { commit_sha } => {
            finish_verified_publish(state, host, target, binding, (&inflight, &commit_sha))
                .await
                .map(Some)
        }
    }
}

async fn reconcile_in_flight_via_github<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    target: PublishTarget<'_>,
    binding: CheckoutBinding,
    mut inflight: PushInFlight,
) -> Result<Option<Value>, HostError> {
    let (owner, name) = split_repo(&inflight.repo)
        .ok_or_else(|| HostError::new("invalid_argument", "repo must be owner/name"))?;
    let tip = read_branch(host, owner, name, Some(&inflight.branch))
        .await
        .map_err(|err| {
            HostError::new(
                "published_unreconciled",
                format!(
                    "could not verify prior push to {}:{} ({}): {}",
                    inflight.repo, inflight.branch, err.code, err.message
                ),
            )
        })?;
    let landed = tip.exists
        && tip.tree_sha.as_deref() == Some(inflight.expected_tree_sha.as_str())
        && tip.parents.len() == 1
        && tip.parents[0] == inflight.parent_sha;
    if landed {
        let Some(commit_sha) = tip.commit_sha.filter(|sha| is_hex_sha(sha)) else {
            return Err(HostError::new(
                "published_unreconciled",
                format!(
                    "read_branch for {}:{} matched tree and parent but returned invalid commit_sha",
                    inflight.repo, inflight.branch
                ),
            ));
        };
        persist_verified_receipt(host, target.key, &mut inflight, &commit_sha).await?;
        return finish_verified_publish(state, host, target, binding, (&inflight, &commit_sha))
            .await
            .map(Some);
    }
    let known_unlanded = (!tip.exists && inflight.create_branch)
        || (tip.exists && tip.commit_sha.as_deref() == Some(inflight.parent_sha.as_str()));
    if known_unlanded {
        store::del_kv(host, NS_PUSH_INFLIGHT, target.key).await?;
        if session_is_closed(host, target.session_id).await {
            let _ = store::del_kv(host, NS_PUSH_BINDING, target.key).await;
        }
        return Ok(None);
    }
    let remote = tip.commit_sha.as_deref().unwrap_or("absent");
    Err(HostError::new(
        "push_conflict",
        format!(
            "cannot decide prior push to {}:{}: remote ref is at {remote} instead of expected parent {}",
            inflight.repo, inflight.branch, inflight.parent_sha
        ),
    ))
}

async fn persist_verified_receipt<H: Host + ?Sized>(
    host: &H,
    key: &str,
    inflight: &mut PushInFlight,
    commit_sha: &str,
) -> Result<(), HostError> {
    inflight.state = InFlightState::VerifiedReceipt {
        commit_sha: commit_sha.to_owned(),
    };
    store::put_kv(host, NS_PUSH_INFLIGHT, key, inflight)
        .await
        .map_err(|err| {
            HostError::new(
                "published_unreconciled",
                format!("commit {commit_sha} was published but saving receipt failed: {}", err.message),
            )
        })
}

async fn run_frozen_push<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    pending: &PendingPush,
) -> Result<Value, HostError> {
    if host.now_ms() >= pending.expires_at_ms {
        return Err(HostError::new("approval_expired", "pending push approval expired"));
    }
    require_room_repo(host, &pending.room_id, &pending.repo).await?;
    let key = push_binding_key(&pending.session_id, &pending.repo);
    let target = PublishTarget {
        session_id: &pending.session_id,
        key: &key,
        status: "pushed",
    };
    if let Some(existing) = store::get_kv::<_, PushInFlight>(host, NS_PUSH_INFLIGHT, &key).await? {
        let same_pending = existing.pending_id == pending.pending_id;
        let binding =
            load_binding_for_reconcile(host, &pending.session_id, &pending.repo, &pending.branch)
                .await?;
        if let Some(reconciled) =
            reconcile_inflight(state, host, target, binding, existing).await?
            && same_pending
        {
            return Ok(reconciled);
        }
    }
    let ready = load_ready_binding(
        host,
        &pending.session_id,
        &pending.workspace_id,
        &pending.repo,
        &pending.branch,
    )
    .await?;
    verify_binding_matches_pending(&ready, pending)?;
    let (files_committed, files_deleted) = count_entries(&pending.entries);
    let payload = build_commit_payload(pending)?;
    let mut inflight = build_inflight(pending, files_committed, files_deleted);
    store::put_kv(host, NS_PUSH_INFLIGHT, &key, &inflight).await?;
    let receipt = match invoke_commit_files(host, pending, payload).await {
        Ok(receipt) => receipt,
        Err(err) if is_pre_publish_error(&err.code) => {
            let _ = store::del_kv(host, NS_PUSH_INFLIGHT, &key).await;
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    persist_verified_receipt(host, &key, &mut inflight, &receipt.commit_sha).await?;
    finish_verified_publish(
        state,
        host,
        target,
        ready.binding,
        (&inflight, &receipt.commit_sha),
    )
    .await
}

async fn finish_verified_publish<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    target: PublishTarget<'_>,
    mut binding: CheckoutBinding,
    verified: (&PushInFlight, &str),
) -> Result<Value, HostError> {
    let (inflight, commit_sha) = verified;
    match &mut binding.state {
        CheckoutBindingState::Ready {
            github_parent_sha,
            expected_base_tree_sha,
            last_head_sha,
        } => {
            *github_parent_sha = commit_sha.to_owned();
            *expected_base_tree_sha = inflight.expected_tree_sha.clone();
            if let Some(head_sha) = inflight.head_sha.as_ref() {
                *last_head_sha = Some(head_sha.clone());
            }
        }
        CheckoutBindingState::Hydrating { .. } => {
            return Err(HostError::new(
                "checkout_not_ready",
                "checkout binding is not ready",
            ));
        }
    }
    if let Err(err) = store::put_kv(host, NS_PUSH_BINDING, target.key, &binding).await {
        return Err(HostError::new(
            "published_unreconciled",
            format!(
                "commit {commit_sha} was published; saving checkout binding failed ({}): retry push to reconcile",
                err.message
            ),
        ));
    }
    let _ = store::del_kv(host, NS_PUSH_INFLIGHT, target.key).await;
    if session_is_closed(host, target.session_id).await {
        let _ = store::del_kv(host, NS_PUSH_BINDING, target.key).await;
    }
    delete_pending(host, &inflight.pending_id).await;
    let gc_pin_warning = mark_published_best_effort(state, target.session_id, inflight).await;
    let note = (target.status == "reconciled_prior_push").then(|| {
        "reconciled an earlier in-flight push; current workspace edits were not exported or pushed"
            .to_owned()
    });
    encode(&PushSuccessRes {
        ok: true,
        status: target.status,
        repo: inflight.repo.clone(),
        branch: inflight.branch.clone(),
        commit_sha: commit_sha.to_owned(),
        tree_sha: inflight.expected_tree_sha.clone(),
        parent_sha: inflight.parent_sha.clone(),
        files_committed: inflight.files_committed,
        files_deleted: inflight.files_deleted,
        note,
        gc_pin_warning,
    })
}

fn build_inflight(
    pending: &PendingPush,
    files_committed: usize,
    files_deleted: usize,
) -> PushInFlight {
    PushInFlight {
        pending_id: pending.pending_id.clone(),
        provider_id: pending.provider_id.clone(),
        service: pending.service.clone(),
        workspace_id: pending.workspace_id.clone(),
        generation: pending.generation.clone(),
        repo_subpath: pending.repo_subpath.clone(),
        repo: pending.repo.clone(),
        branch: pending.branch.clone(),
        create_branch: pending.create_branch,
        parent_sha: pending.parent_sha.clone(),
        expected_tree_sha: pending.expected_tree_sha.clone(),
        head_sha: pending.head_sha.clone(),
        files_committed,
        files_deleted,
        state: InFlightState::InFlight,
    }
}

async fn resolve_awake_pin<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(String, String, Option<String>), HostError> {
    let req = SessionComputeReq {
        session_id: session_id.to_owned(),
    };
    let binding: SessionComputeRes = call_json(host, services::COMPUTE, "get_session_compute", &req)
        .await
        .map_err(|_| sandbox_required_error())?;
    let pin = binding.pin.ok_or_else(sandbox_required_error)?;
    let (provider_id, service) = (pin.provider_id.trim(), pin.service.trim());
    if provider_id.is_empty() || service.is_empty() {
        return Err(sandbox_required_error());
    }
    let status_req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    let status: ComputeStatus = call_json(host, services::COMPUTE, "status", &status_req)
        .await
        .map_err(|_| compute_unavailable_error())?;
    if status.state != ComputeState::Awake {
        return Err(compute_unavailable_error());
    }
    Ok((provider_id.to_owned(), service.to_owned(), pin.generation))
}

async fn resolve_live_compute<'a, H: Host + ?Sized>(
    state: &'a RoomsState,
    host: &H,
    session_id: &str,
) -> Result<LiveComputeSession<'a>, HostError> {
    let transfer = state.compute_export.as_deref().ok_or_else(|| {
        HostError::new(
            "compute_unavailable",
            "workspace changeset export is not configured on this host",
        )
    })?;
    let (provider_id, service, pinned_gen) = resolve_awake_pin(host, session_id).await?;
    let identity = transfer
        .resolve_workspace_identity(WorkspaceIdentityReq {
            session_id: session_id.to_owned(),
            provider_id: provider_id.clone(),
            service: service.clone(),
            expected_generation: pinned_gen.clone(),
        })
        .await?;
    let (generation, workspace_id) = (identity.generation.trim(), identity.workspace_id.trim());
    if generation.is_empty() || workspace_id.is_empty() {
        return Err(compute_unavailable_error());
    }
    if pinned_gen
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .is_some_and(|expected| expected != generation)
    {
        return Err(HostError::new(
            "sandbox_generation_changed",
            "sandbox generation did not match pinned compute generation",
        ));
    }
    Ok(LiveComputeSession {
        transfer,
        provider_id,
        service,
        generation: generation.to_owned(),
        workspace_id: workspace_id.to_owned(),
    })
}

async fn export_changes(
    live: &LiveComputeSession<'_>,
    session_id: &str,
    ready: &ReadyBinding,
) -> Result<ExportWorkspaceChangesRes, HostError> {
    let req = ExportWorkspaceChangesReq {
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        repo_subpath: Some(ready.binding.repo_subpath.clone()),
        base_tree_sha: ready.expected_base_tree_sha.clone(),
        base_commit_sha: ready.last_head_sha.clone(),
        expected_generation: live.generation.clone(),
        expected_workspace_id: live.workspace_id.clone(),
        max_entries: MAX_PUSH_ENTRIES,
        max_file_bytes: MAX_PUSH_FILE_BYTES,
        max_total_bytes: MAX_PUSH_TOTAL_BYTES,
    };
    let res = live.transfer.export_workspace_changes(req).await?;
    if res.generation != live.generation || res.workspace_id != live.workspace_id {
        return Err(HostError::new(
            "sandbox_generation_changed",
            "sandbox identity changed during changeset export",
        ));
    }
    if res.base_tree_sha != ready.expected_base_tree_sha {
        return Err(HostError::new(
            "base_tree_mismatch",
            "exported changeset base tree did not match host checkout binding",
        ));
    }
    validate_hex_sha(&res.snapshot_tree_sha, "snapshot_tree_sha")?;
    if let Some(head_sha) = res.head_sha.as_deref() {
        validate_hex_sha(head_sha, "head_sha")?;
    }
    Ok(res)
}

fn freeze_pending_push(
    meta: (i64, &str, &str),
    live: &LiveComputeSession<'_>,
    ready: &ReadyBinding,
    req: &PushToolReq,
    exported: ExportWorkspaceChangesRes,
) -> Result<PendingPush, HostError> {
    let (now_ms, room_id, session_id) = meta;
    validate_exported_entries(&exported.entries)?;
    let message = resolve_commit_message(req.message.as_deref(), &exported.commit_subjects);
    let expires_at_ms = now_ms.saturating_add(DEFAULT_PENDING_TTL_MS);
    let mut pending = PendingPush {
        pending_id: String::new(),
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        workspace_id: live.workspace_id.clone(),
        generation: live.generation.clone(),
        repo_subpath: Some(ready.binding.repo_subpath.clone()),
        repo: ready.binding.repo.clone(),
        branch: req.branch.clone(),
        create_branch: req.create_branch,
        message,
        parent_sha: ready.github_parent_sha.clone(),
        expected_tree_sha: exported.snapshot_tree_sha,
        base_tree_sha: ready.expected_base_tree_sha.clone(),
        head_sha: exported.head_sha,
        expires_at_ms,
        entries: exported.entries,
    };
    pending.pending_id = compute_pending_id(&pending)?;
    Ok(pending)
}

async fn submit_push_approval<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
) -> Result<Value, HostError> {
    let (file_count, delete_count) = count_entries(&pending.entries);
    let paths = summarize_paths(&pending.entries);
    let short_tree = &pending.expected_tree_sha[..12];
    let summary = format!(
        "push {} ({file_count} file(s), {delete_count} deletion(s)) to {}:{}",
        short_tree, pending.repo, pending.branch
    );
    let payload = json!({
        "plugin_id": ID,
        "kind": PUSH_OP_KIND,
        "room_id": pending.room_id,
        "actor": Principal::session(&pending.session_id),
        "args": {
            "pending_id": pending.pending_id,
            "repo": pending.repo,
            "branch": pending.branch,
            "create_branch": pending.create_branch,
            "parent_sha": pending.parent_sha,
            "expected_tree_sha": pending.expected_tree_sha,
            "files": file_count,
            "deletes": delete_count,
        },
        "summary": summary,
        "class": "delegated",
        "execute_service": SERVICE,
        "card": {
            "title": format!("Push to {} ({})", pending.repo, pending.branch),
            "body": format!("{file_count} file(s), {delete_count} deletion(s), tree {short_tree}"),
            "details": {
                "repo": pending.repo,
                "branch": pending.branch,
                "create_branch": pending.create_branch,
                "parent_sha": pending.parent_sha,
                "snapshot_tree_sha": pending.expected_tree_sha,
                "file_count": file_count,
                "delete_count": delete_count,
                "paths": paths,
                "message": pending.message,
            }
        }
    });
    let Ok(value) = host.emit_intercept(TOPIC_APPROVAL_CHECK, payload).await else {
        delete_pending(host, &pending.pending_id).await;
        return Err(approval_unavailable_error());
    };
    handle_approval_response(host, pending, &value).await
}

async fn handle_approval_response<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
    value: &Value,
) -> Result<Value, HostError> {
    let Some(op) = value.get("operation") else {
        delete_pending(host, &pending.pending_id).await;
        return Err(approval_unavailable_error());
    };
    match op.get("state").and_then(Value::as_str) {
        Some("done") => Ok(op
            .get("result")
            .and_then(|r| r.get("output"))
            .cloned()
            .unwrap_or(Value::Null)),
        Some("pending") => {
            let op_id = op.get("id").and_then(Value::as_str).unwrap_or("unknown");
            let expires = op
                .get("expires_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(pending.expires_at_ms);
            update_pending_meta(host, pending, Some(op_id.to_owned()), expires).await;
            Ok(json!({
                "ok": true,
                "status": "pending_approval",
                "op_id": op_id,
            }))
        }
        Some("denied") => {
            delete_pending(host, &pending.pending_id).await;
            let reason = op
                .get("decision_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("push approval was denied");
            Err(HostError::new("approval_denied", reason))
        }
        Some("failed") => {
            delete_pending(host, &pending.pending_id).await;
            let result = op.get("result");
            let code = result
                .and_then(|r| r.get("cause"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("approval_failed");
            let msg = result
                .and_then(|r| r.get("summary"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("approved push failed");
            Err(HostError::new(code, msg))
        }
        _ => {
            delete_pending(host, &pending.pending_id).await;
            Err(approval_unavailable_error())
        }
    }
}

async fn invoke_commit_files<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
    payload: Value,
) -> Result<CommitFilesReceipt, HostError> {
    let raw = match host.call(services::GITHUB, "commit_files", payload).await {
        Ok(val) => val,
        Err(err) if is_pre_publish_error(&err.code) => return Err(err),
        Err(err) => {
            return Err(HostError::new(
                "published_unreconciled",
                format!(
                    "commit_files returned an ambiguous error ({}): {}",
                    err.code, err.message
                ),
            ));
        }
    };
    let receipt: CommitFilesReceipt = serde_json::from_value(raw).map_err(|err| {
        HostError::new(
            "published_unreconciled",
            format!("commit_files receipt could not be decoded: {err}"),
        )
    })?;
    if !is_hex_sha(&receipt.commit_sha)
        || receipt.tree_sha != pending.expected_tree_sha
        || receipt.parent_sha != pending.parent_sha
    {
        return Err(HostError::new(
            "published_unreconciled",
            "commit_files receipt did not match expected commit, tree, and parent SHAs",
        ));
    }
    Ok(receipt)
}

async fn mark_published_best_effort(
    state: &RoomsState,
    session_id: &str,
    inflight: &PushInFlight,
) -> Option<String> {
    let Some(transfer) = state.compute_export.as_deref() else {
        return Some("compute export adapter unavailable for mark_workspace_published".to_owned());
    };
    let req = MarkWorkspacePublishedReq {
        session_id: session_id.to_owned(),
        provider_id: inflight.provider_id.clone(),
        service: inflight.service.clone(),
        repo_subpath: inflight.repo_subpath.clone(),
        snapshot_tree_sha: inflight.expected_tree_sha.clone(),
        expected_generation: inflight.generation.clone(),
        expected_workspace_id: inflight.workspace_id.clone(),
    };
    match transfer.mark_workspace_published(req).await {
        Ok(_) => None,
        Err(err) => Some(format!(
            "mark_workspace_published failed ({}): {}",
            err.code, err.message
        )),
    }
}

fn build_commit_payload(pending: &PendingPush) -> Result<Value, HostError> {
    let (owner, repo) = split_repo(&pending.repo)
        .ok_or_else(|| HostError::new("invalid_argument", "repo must be owner/name"))?;
    let mut files = Vec::new();
    let mut deleted_paths = Vec::new();
    for entry in &pending.entries {
        match entry {
            ExportedChangeEntry::File {
                path,
                mode,
                bytes_base64,
                ..
            } => {
                files.push(json!({
                    "path": path,
                    "content": bytes_base64,
                    "encoding": "base64",
                    "mode": mode,
                }));
            }
            ExportedChangeEntry::Delete { path } => deleted_paths.push(path.clone()),
        }
    }
    Ok(json!({
        "owner": owner,
        "repo": repo,
        "branch": pending.branch,
        "parent_sha": pending.parent_sha,
        "message": pending.message,
        "files": files,
        "deleted_paths": deleted_paths,
        "create_branch": pending.create_branch,
        "expected_tree_sha": pending.expected_tree_sha,
    }))
}

async fn require_room_repo<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
) -> Result<(), HostError> {
    let meta = ops::load_meta(host, room_id).await?;
    if !meta
        .repos
        .iter()
        .any(|entry| entry.repo.eq_ignore_ascii_case(repo))
    {
        return Err(HostError::new(
            "repo_not_authorized",
            format!("repository '{repo}' is not registered in this room"),
        ));
    }
    Ok(())
}

fn verify_binding_matches_pending(
    ready: &ReadyBinding,
    pending: &PendingPush,
) -> Result<(), HostError> {
    if ready.binding.workspace_id != pending.workspace_id
        || ready.binding.branch != pending.branch
        || ready.expected_base_tree_sha != pending.base_tree_sha
        || ready.github_parent_sha != pending.parent_sha
        || pending.repo_subpath.as_deref() != Some(ready.binding.repo_subpath.as_str())
    {
        return Err(HostError::new(
            "stale_push",
            "checkout binding advanced or changed since push approval was requested",
        ));
    }
    Ok(())
}

fn sandbox_required_error() -> HostError {
    HostError::new(
        "sandbox_required",
        "an active remote compute sandbox is required to push changes",
    )
}

fn compute_unavailable_error() -> HostError {
    HostError::new(
        "compute_unavailable",
        "the session's bound compute sandbox is not awake with a live identity",
    )
}

fn approval_unavailable_error() -> HostError {
    HostError::new(
        "approval_unavailable",
        "push requires the dyna.ops approval gate",
    )
}
