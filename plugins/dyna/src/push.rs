use dyna_room::repo::split_repo;
use dyna_room::types::Principal;
use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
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
    read_branch, session_is_open,
};
use crate::manifest::{ID, SERVICE, TOPIC_APPROVAL_CHECK};
use crate::ops::{self, ExecuteApprovedReq};
pub(crate) use crate::push_store::{
    BranchPushState, InFlightState, MAX_PUSH_ENTRIES, MAX_PUSH_FILE_BYTES, MAX_PUSH_TOTAL_BYTES,
    NS_PUSH_BRANCH, NS_PUSH_INFLIGHT, NS_PUSH_SLOT, PUSH_OP_KIND, PushInFlight, PushSlot,
    ReadyBinding, approval_unavailable_error, clear_branch_states, compute_unavailable_error,
    count_entries, denied_op_error, failed_op_error, fetch_op_record,
    has_inflight_for_branch_or_legacy, is_hex_sha, is_pre_publish_error, list_slots,
    load_ready_binding, load_ready_binding_for_branch, push_branch_key, push_slot_key,
    release_slot_if_owner, reserve_slot_under_gate, resolve_commit_message, sandbox_required_error,
    stamp_slot_op_under_gate, summarize_paths, sweep_session_branch_states, validate_branch,
    validate_exported_entries, validate_hex_sha, validate_repo, verify_binding_workspace,
    withdraw_displaced_op,
};
use crate::store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntentSettlement {
    None,
    Settled,
}

enum IntentOutcome {
    Adopted(String),
    ClearedUnlanded,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PushToolReq {
    pub repo: String,
    pub branch: String,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApprovedPushArgs {
    nonce: String,
    repo: String,
    branch: String,
    create_branch: bool,
    parent_sha: String,
    base_tree_sha: String,
    expected_tree_sha: String,
    message: String,
}

struct PushSubmission {
    parent_sha: String,
    base_tree_sha: String,
    tree_sha: String,
    create_branch: bool,
    commit_message: String,
}

struct BranchPushBase {
    parent_sha: String,
    base_tree_sha: String,
    last_head_sha: Option<String>,
    create_branch: bool,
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
    gc_pin_warning: Option<String>,
}

struct LiveComputeSession<'a> {
    transfer: &'a dyn ComputeExportTransfer,
    provider_id: String,
    service: String,
    generation: String,
    workspace_id: String,
}

pub(crate) async fn on_op_decided<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    event: Value,
) {
    let op_state = event.get("state").and_then(Value::as_str);
    if !matches!(
        op_state,
        Some("denied" | "withdrawn" | "expired" | "failed" | "done")
    ) {
        return;
    }
    let Some(op_id) = event.get("op_id").and_then(Value::as_str) else {
        return;
    };
    let Ok(slots) = list_slots(host, "").await else {
        return;
    };
    for (slot_key, slot) in slots {
        if slot.op_id.as_deref() != Some(op_id) {
            continue;
        }
        let gate_key = checkout_gate_key(&slot.session_id, &slot.repo);
        let _hold = state.gate(&gate_key).hold_owned().await;
        release_slot_if_owner(host, &slot_key, &slot.nonce).await;
    }
}

pub(crate) async fn cleanup_session_slots<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    closed: &[String],
) {
    for sid in closed {
        let Ok(slots) = list_slots(host, &format!("{sid}:")).await else {
            continue;
        };
        for (slot_key, slot) in slots {
            let gate_key = checkout_gate_key(&slot.session_id, &slot.repo);
            let _hold = state.gate(&gate_key).hold_owned().await;
            release_slot_if_owner(host, &slot_key, &slot.nonce).await;
        }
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
    if has_inflight_for_branch_or_legacy(host, session_id, &req.repo, &req.branch).await? {
        return Err(HostError::new(
            "published_unreconciled",
            format!(
                "an earlier push to {}:{} is awaiting host reconciliation",
                req.repo, req.branch
            ),
        ));
    }
    let ready = load_ready_binding_for_branch(host, session_id, &req.repo, &req.branch).await?;
    let base = resolve_branch_push_base(host, &ready, &req.branch).await?;
    let live = resolve_live_compute(state, host, session_id).await?;
    verify_binding_workspace(&ready, &live.workspace_id)?;
    let exported = export_changes(
        &live,
        session_id,
        &ready.binding.repo_subpath,
        &base.base_tree_sha,
        base.last_head_sha.as_deref(),
    )
    .await?;
    if exported.entries.is_empty() {
        return Ok(json!({
            "ok": true,
            "status": "nothing_to_push",
            "repo": ready.binding.repo,
            "branch": req.branch,
        }));
    }
    validate_exported_entries(&exported.entries)?;
    let mut slot = build_push_slot(room_id, session_id, &ready.binding.repo, &req.branch)?;
    let submission = PushSubmission {
        parent_sha: base.parent_sha,
        base_tree_sha: base.base_tree_sha,
        tree_sha: exported.snapshot_tree_sha.clone(),
        create_branch: base.create_branch,
        commit_message: resolve_commit_message(req.message.as_deref(), &exported.commit_subjects),
    };
    {
        let gate_key = checkout_gate_key(session_id, &slot.repo);
        let _hold = state.gate(&gate_key).hold_owned().await;
        reserve_slot_under_gate(host, &mut slot).await?;
    }
    submit_push_approval(state, host, &slot, &submission, &exported).await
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
    let Some(session_id) = req.actor.session_id() else {
        return Err(HostError::new(
            "forbidden",
            "approved push requires a session actor",
        ));
    };
    let gate_key = checkout_gate_key(session_id, &args.repo);
    let _hold = state.gate(&gate_key).hold_owned().await;
    let outcome = run_approved_push(state, host, &req.room_id, session_id, &args).await;
    let slot_key = push_slot_key(session_id, &args.repo, &args.branch);
    release_slot_if_owner(host, &slot_key, &args.nonce).await;
    outcome
}

pub(crate) async fn reconcile_retained_intents<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
) -> Result<Vec<String>, HostError> {
    let req = KvListReq {
        namespace: NS_PUSH_INFLIGHT.to_owned(),
        prefix: String::new(),
    };
    let list: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut diagnostics = Vec::new();
    for entry in list.entries {
        let gate_key = decode::<PushInFlight>(entry.value)
            .map(|inflight| checkout_gate_key(&inflight.session_id, &inflight.repo))
            .unwrap_or_else(|_| format!("hydrate:{}", entry.key));
        let _hold = state.gate(&gate_key).hold_owned().await;
        if let Err(err) = reconcile_single_inflight_under_gate(state, host, &entry.key).await {
            diagnostics.push(format!("{}: {} ({})", entry.key, err.code, err.message));
        }
    }
    Ok(diagnostics)
}

pub(crate) async fn reconcile_inflight_under_gate<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    binding_key: &str,
) -> Result<IntentSettlement, HostError> {
    let mut keys = Vec::new();
    if store::get_kv::<_, Value>(host, NS_PUSH_INFLIGHT, binding_key)
        .await?
        .is_some()
    {
        keys.push(binding_key.to_owned());
    }
    let req = KvListReq {
        namespace: NS_PUSH_INFLIGHT.to_owned(),
        prefix: format!("{binding_key}:"),
    };
    let list: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    for entry in list.entries {
        keys.push(entry.key);
    }
    let mut settled = false;
    for inflight_key in keys {
        if reconcile_single_inflight_under_gate(state, host, &inflight_key).await?
            == IntentSettlement::Settled
        {
            settled = true;
        }
    }
    Ok(if settled {
        IntentSettlement::Settled
    } else {
        IntentSettlement::None
    })
}

async fn reconcile_single_inflight_under_gate<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    inflight_key: &str,
) -> Result<IntentSettlement, HostError> {
    let Some(mut inflight) =
        store::get_kv::<_, PushInFlight>(host, NS_PUSH_INFLIGHT, inflight_key).await?
    else {
        return Ok(IntentSettlement::None);
    };
    let is_open = session_is_open(host, &inflight.room_id, &inflight.session_id).await?;
    let outcome = decide_intent_outcome(host, inflight_key, &mut inflight).await?;
    if !is_open {
        let binding_key = push_binding_key(&inflight.session_id, &inflight.repo);
        let branch_key = push_branch_key(&inflight.session_id, &inflight.repo, &inflight.branch);
        store::del_kv(host, NS_PUSH_BRANCH, &branch_key).await?;
        store::del_kv(host, NS_PUSH_BINDING, &binding_key).await?;
        store::del_kv(host, NS_PUSH_INFLIGHT, inflight_key).await?;
        return Ok(IntentSettlement::Settled);
    }
    match outcome {
        IntentOutcome::Adopted(commit_sha) => {
            adopt_for_open_session(state, host, inflight_key, &inflight, &commit_sha).await?;
            Ok(IntentSettlement::Settled)
        }
        IntentOutcome::ClearedUnlanded => {
            store::del_kv(host, NS_PUSH_INFLIGHT, inflight_key).await?;
            Ok(IntentSettlement::Settled)
        }
    }
}

async fn decide_intent_outcome<H: Host + ?Sized>(
    host: &H,
    key: &str,
    inflight: &mut PushInFlight,
) -> Result<IntentOutcome, HostError> {
    if let InFlightState::VerifiedReceipt { commit_sha } = &inflight.state {
        return Ok(IntentOutcome::Adopted(commit_sha.clone()));
    }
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
        persist_verified_receipt(host, key, inflight, &commit_sha).await?;
        return Ok(IntentOutcome::Adopted(commit_sha));
    }
    let known_unlanded = (!tip.exists && inflight.create_branch)
        || (tip.exists && tip.commit_sha.as_deref() == Some(inflight.parent_sha.as_str()));
    if known_unlanded {
        return Ok(IntentOutcome::ClearedUnlanded);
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

async fn adopt_for_open_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    inflight_key: &str,
    inflight: &PushInFlight,
    commit_sha: &str,
) -> Result<(), HostError> {
    let branch_key = push_branch_key(&inflight.session_id, &inflight.repo, &inflight.branch);
    let binding_key = push_binding_key(&inflight.session_id, &inflight.repo);
    if store::get_kv::<_, CheckoutBinding>(host, NS_PUSH_BINDING, &binding_key)
        .await?
        .is_some_and(|b| matches!(b.state, CheckoutBindingState::Ready { .. }))
    {
        let next_state = BranchPushState {
            commit_sha: commit_sha.to_owned(),
            tree_sha: inflight.expected_tree_sha.clone(),
            last_head_sha: inflight.head_sha.clone(),
        };
        match write_branch_state_if_open(
            state,
            host,
            (&inflight.room_id, &inflight.session_id),
            &branch_key,
            &next_state,
        )
        .await
        {
            Ok(()) => {}
            Err(err) if err.code == "session_closed" => {
                store::del_kv(host, NS_PUSH_BRANCH, &branch_key).await?;
                store::del_kv(host, NS_PUSH_BINDING, &binding_key).await?;
            }
            Err(err) => {
                return Err(HostError::new(
                    "published_unreconciled",
                    format!("saving branch push state failed: {}", err.message),
                ));
            }
        }
    }
    store::del_kv(host, NS_PUSH_INFLIGHT, inflight_key).await?;
    let _ = mark_published_best_effort(state, &inflight.session_id, inflight).await;
    Ok(())
}

async fn write_branch_state_if_open<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    branch_key: &str,
    branch_state: &BranchPushState,
) -> Result<(), HostError> {
    let _room = state.gate(&store::room_key(room_id)).hold_owned().await;
    if !session_is_open(host, room_id, session_id).await? {
        return Err(HostError::new(
            "session_closed",
            format!("session '{session_id}' is closed"),
        ));
    }
    store::put_kv(host, NS_PUSH_BRANCH, branch_key, branch_state).await
}

async fn resolve_branch_push_base<H: Host + ?Sized>(
    host: &H,
    ready: &ReadyBinding,
    branch: &str,
) -> Result<BranchPushBase, HostError> {
    let (owner, repo_name) = split_repo(&ready.binding.repo)
        .ok_or_else(|| HostError::new("invalid_argument", "repo must be owner/name"))?;
    let target_tip = read_branch(host, owner, repo_name, Some(branch)).await?;
    let create_branch = !target_tip.exists;
    let branch_key = push_branch_key(&ready.binding.session_id, &ready.binding.repo, branch);
    if let Some(prev) = store::get_kv::<_, BranchPushState>(host, NS_PUSH_BRANCH, &branch_key).await? {
        return Ok(BranchPushBase {
            parent_sha: prev.commit_sha,
            base_tree_sha: prev.tree_sha,
            last_head_sha: prev.last_head_sha,
            create_branch,
        });
    }
    if branch != ready.binding.branch && target_tip.exists {
        return Err(HostError::new(
            "branch_not_owned",
            format!(
                "pick a new {}-<topic> name; this checkout cannot continue a branch it didn't push",
                ready.binding.branch
            ),
        ));
    }
    Ok(BranchPushBase {
        parent_sha: ready.github_parent_sha.clone(),
        base_tree_sha: ready.expected_base_tree_sha.clone(),
        last_head_sha: ready.last_head_sha.clone(),
        create_branch,
    })
}

async fn verify_approved_branch_base<H: Host + ?Sized>(
    host: &H,
    ready: &ReadyBinding,
    args: &ApprovedPushArgs,
) -> Result<Option<String>, HostError> {
    let branch_key = push_branch_key(&ready.binding.session_id, &ready.binding.repo, &args.branch);
    if let Some(prev) = store::get_kv::<_, BranchPushState>(host, NS_PUSH_BRANCH, &branch_key).await? {
        if prev.commit_sha != args.parent_sha || prev.tree_sha != args.base_tree_sha {
            return Err(HostError::new(
                "stale_changes",
                "branch push base changed since push approval was requested",
            ));
        }
        return Ok(prev.last_head_sha);
    }
    if args.create_branch
        && (ready.github_parent_sha != args.parent_sha
            || ready.expected_base_tree_sha != args.base_tree_sha)
    {
        return Err(HostError::new(
            "stale_changes",
            "checkout parent changed since push approval was requested",
        ));
    }
    Ok(ready.last_head_sha.clone())
}

async fn run_approved_push<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    args: &ApprovedPushArgs,
) -> Result<Value, HostError> {
    require_room_repo(host, room_id, &args.repo).await?;
    let slot_key = push_slot_key(session_id, &args.repo, &args.branch);
    let current_slot = store::get_kv::<_, PushSlot>(host, NS_PUSH_SLOT, &slot_key).await?;
    if current_slot.as_ref().map(|s| s.nonce.as_str()) != Some(args.nonce.as_str()) {
        return Err(HostError::new(
            "superseded",
            "approved push was superseded by a newer reservation",
        ));
    }
    let branch_key = push_branch_key(session_id, &args.repo, &args.branch);
    if has_inflight_for_branch_or_legacy(host, session_id, &args.repo, &args.branch).await? {
        return Err(HostError::new(
            "published_unreconciled",
            format!("an earlier push to {}:{} is awaiting host reconciliation", args.repo, args.branch),
        ));
    }
    let live = resolve_live_compute(state, host, session_id).await?;
    let ready =
        load_ready_binding(host, session_id, &live.workspace_id, &args.repo, &args.branch).await?;
    let last_head = verify_approved_branch_base(host, &ready, args).await?;
    let exported = export_changes(
        &live,
        session_id,
        &ready.binding.repo_subpath,
        &args.base_tree_sha,
        last_head.as_deref(),
    )
    .await?;
    if exported.entries.is_empty() || exported.snapshot_tree_sha != args.expected_tree_sha {
        return Err(HostError::new(
            "stale_changes",
            "workspace tree changed since push approval was requested",
        ));
    }
    validate_exported_entries(&exported.entries)?;
    let payload = build_commit_payload(args, &exported.entries)?;
    let mut inflight = reserve_inflight_under_room_gate(
        state,
        host,
        (room_id, session_id, &branch_key),
        &live,
        (args, &exported),
    )
    .await?;
    let receipt = match invoke_commit_files(host, &inflight, payload).await {
        Ok(receipt) => receipt,
        Err(err) if is_pre_publish_error(&err.code) => {
            let _ = store::del_kv(host, NS_PUSH_INFLIGHT, &branch_key).await;
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    persist_verified_receipt(host, &branch_key, &mut inflight, &receipt.commit_sha).await?;
    finish_verified_publish(state, host, &branch_key, (&inflight, &receipt.commit_sha)).await
}

async fn reserve_inflight_under_room_gate<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str, &str),
    live: &LiveComputeSession<'_>,
    approved: (&ApprovedPushArgs, &ExportWorkspaceChangesRes),
) -> Result<PushInFlight, HostError> {
    let (room_id, session_id, branch_key) = ids;
    let (args, exported) = approved;
    let _room = state.gate(&store::room_key(room_id)).hold_owned().await;
    if !session_is_open(host, room_id, session_id).await? {
        return Err(HostError::new("session_closed", "session is closed"));
    }
    require_room_repo(host, room_id, &args.repo).await?;
    let fresh =
        load_ready_binding(host, session_id, &live.workspace_id, &args.repo, &args.branch).await?;
    let _ = verify_approved_branch_base(host, &fresh, args).await?;
    if has_inflight_for_branch_or_legacy(host, session_id, &args.repo, &args.branch).await? {
        return Err(HostError::new(
            "published_unreconciled",
            "an earlier push intent is still unsettled",
        ));
    }
    let (files_committed, files_deleted) = count_entries(&exported.entries);
    let inflight = PushInFlight {
        nonce: args.nonce.clone(),
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        workspace_id: live.workspace_id.clone(),
        generation: live.generation.clone(),
        repo_subpath: Some(fresh.binding.repo_subpath.clone()),
        repo: fresh.binding.repo.clone(),
        branch: args.branch.clone(),
        create_branch: args.create_branch,
        parent_sha: args.parent_sha.clone(),
        expected_tree_sha: args.expected_tree_sha.clone(),
        head_sha: exported.head_sha.clone(),
        files_committed,
        files_deleted,
        state: InFlightState::InFlight,
    };
    store::put_kv(host, NS_PUSH_INFLIGHT, branch_key, &inflight).await?;
    Ok(inflight)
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
                format!(
                    "commit {commit_sha} was published but saving receipt failed: {}",
                    err.message
                ),
            )
        })
}

async fn finish_verified_publish<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    branch_key: &str,
    verified: (&PushInFlight, &str),
) -> Result<Value, HostError> {
    let (inflight, commit_sha) = verified;
    let next_state = BranchPushState {
        commit_sha: commit_sha.to_owned(),
        tree_sha: inflight.expected_tree_sha.clone(),
        last_head_sha: inflight.head_sha.clone(),
    };
    match write_branch_state_if_open(
        state,
        host,
        (&inflight.room_id, &inflight.session_id),
        branch_key,
        &next_state,
    )
    .await
    {
        Ok(()) => {}
        Err(err) if err.code == "session_closed" => {
            let binding_key = push_binding_key(&inflight.session_id, &inflight.repo);
            let _ = store::del_kv(host, NS_PUSH_BRANCH, branch_key).await;
            store::del_kv(host, NS_PUSH_BINDING, &binding_key)
                .await
                .map_err(|del_err| {
                    HostError::new(
                        "published_unreconciled",
                        format!(
                            "commit {commit_sha} was published; deleting closed binding failed: {}",
                            del_err.message
                        ),
                    )
                })?;
        }
        Err(err) => {
            return Err(HostError::new(
                "published_unreconciled",
                format!(
                    "commit {commit_sha} was published; saving branch push state failed ({})",
                    err.message
                ),
            ));
        }
    }
    let _ = store::del_kv(host, NS_PUSH_INFLIGHT, branch_key).await;
    let gc_pin_warning = mark_published_best_effort(state, &inflight.session_id, inflight).await;
    encode(&PushSuccessRes {
        ok: true,
        status: "pushed",
        repo: inflight.repo.clone(),
        branch: inflight.branch.clone(),
        commit_sha: commit_sha.to_owned(),
        tree_sha: inflight.expected_tree_sha.clone(),
        parent_sha: inflight.parent_sha.clone(),
        files_committed: inflight.files_committed,
        files_deleted: inflight.files_deleted,
        gc_pin_warning,
    })
}

fn build_push_slot(
    room_id: &str,
    session_id: &str,
    repo: &str,
    branch: &str,
) -> Result<PushSlot, HostError> {
    Ok(PushSlot {
        nonce: store::generate_id("push")?,
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        repo: repo.to_owned(),
        branch: branch.to_owned(),
        reserved_at_ms: 0,
        op_id: None,
    })
}

async fn submit_push_approval<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    slot: &PushSlot,
    sub: &PushSubmission,
    exported: &ExportWorkspaceChangesRes,
) -> Result<Value, HostError> {
    let (file_count, delete_count) = count_entries(&exported.entries);
    let path_summary = summarize_paths(&exported.entries);
    let short_tree = &sub.tree_sha[..12];
    let summary = format!(
        "push {} ({file_count} file(s), {delete_count} deletion(s)) to {}:{}",
        short_tree, slot.repo, slot.branch
    );
    let mut body = format!("{file_count} file(s), {delete_count} deletion(s), tree {short_tree}");
    if path_summary.omitted > 0 {
        body.push_str(&format!(", +{} more omitted", path_summary.omitted));
    }
    let mut details = json!({
        "repo": slot.repo,
        "branch": slot.branch,
        "create_branch": sub.create_branch,
        "parent_sha": sub.parent_sha,
        "snapshot_tree_sha": sub.tree_sha,
        "paths": path_summary.paths,
        "message": sub.commit_message,
    });
    if !path_summary.deleted.is_empty()
        && let Some(map) = details.as_object_mut()
    {
        map.insert("deleted".to_owned(), json!(path_summary.deleted));
    }
    let payload = json!({
        "plugin_id": ID,
        "kind": PUSH_OP_KIND,
        "room_id": slot.room_id,
        "actor": Principal::session(&slot.session_id),
        "args": {
            "nonce": slot.nonce,
            "repo": slot.repo,
            "branch": slot.branch,
            "create_branch": sub.create_branch,
            "parent_sha": sub.parent_sha,
            "base_tree_sha": sub.base_tree_sha,
            "expected_tree_sha": sub.tree_sha,
            "message": sub.commit_message,
            "files": file_count,
            "deletes": delete_count,
        },
        "summary": summary,
        "class": "delegated",
        "execute_service": SERVICE,
        "card": {
            "title": format!("Push to {} ({})", slot.repo, slot.branch),
            "body": body,
            "details": details,
        }
    });
    let Ok(value) = host.emit_intercept(TOPIC_APPROVAL_CHECK, payload).await else {
        return Err(approval_unavailable_error());
    };
    handle_approval_response(state, host, slot, &value).await
}

async fn handle_approval_response<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    slot: &PushSlot,
    value: &Value,
) -> Result<Value, HostError> {
    let Some(op) = value.get("operation") else {
        return Err(approval_unavailable_error());
    };
    match op.get("state").and_then(Value::as_str) {
        Some("done") => {
            release_slot_locked(state, host, slot).await;
            Ok(op.get("result").and_then(|r| r.get("output")).cloned().unwrap_or(Value::Null))
        }
        Some("pending") => {
            let op_id = op.get("id").and_then(Value::as_str).unwrap_or("unknown");
            let stamped = {
                let gate_key = checkout_gate_key(&slot.session_id, &slot.repo);
                let _hold = state.gate(&gate_key).hold_owned().await;
                stamp_slot_op_under_gate(host, slot, op_id).await?
            };
            if !stamped {
                return handle_displaced_pending(host, slot, op_id).await;
            }
            Ok(json!({ "ok": true, "status": "pending_approval", "op_id": op_id }))
        }
        Some("denied") => {
            release_slot_locked(state, host, slot).await;
            Err(denied_op_error(op))
        }
        Some("failed") => {
            release_slot_locked(state, host, slot).await;
            Err(failed_op_error(op))
        }
        _ => Err(approval_unavailable_error()),
    }
}

async fn handle_displaced_pending<H: Host + ?Sized>(
    host: &H,
    slot: &PushSlot,
    op_id: &str,
) -> Result<Value, HostError> {
    if let Ok(Some(live_op)) = fetch_op_record(host, &slot.room_id, op_id).await {
        match live_op.get("state").and_then(Value::as_str) {
            Some("done") => {
                return Ok(live_op
                    .get("result")
                    .and_then(|r| r.get("output"))
                    .cloned()
                    .unwrap_or(Value::Null));
            }
            Some("denied") => return Err(denied_op_error(&live_op)),
            Some("failed") => return Err(failed_op_error(&live_op)),
            Some("withdrawn" | "expired") => {
                return Err(HostError::new(
                    "superseded",
                    "push reservation was superseded before approval completed",
                ));
            }
            _ => {}
        }
    }
    withdraw_displaced_op(host, op_id, &slot.session_id).await;
    Err(HostError::new(
        "superseded",
        "push reservation was superseded before approval completed",
    ))
}

async fn release_slot_locked<H: Host + ?Sized>(state: &RoomsState, host: &H, slot: &PushSlot) {
    let gate_key = checkout_gate_key(&slot.session_id, &slot.repo);
    let _hold = state.gate(&gate_key).hold_owned().await;
    let slot_key = push_slot_key(&slot.session_id, &slot.repo, &slot.branch);
    release_slot_if_owner(host, &slot_key, &slot.nonce).await;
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
    repo_subpath: &str,
    base_tree_sha: &str,
    last_head_sha: Option<&str>,
) -> Result<ExportWorkspaceChangesRes, HostError> {
    let req = ExportWorkspaceChangesReq {
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        repo_subpath: Some(repo_subpath.to_owned()),
        base_tree_sha: base_tree_sha.to_owned(),
        base_commit_sha: last_head_sha.map(str::to_owned),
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
    if res.base_tree_sha != base_tree_sha {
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

async fn invoke_commit_files<H: Host + ?Sized>(
    host: &H,
    inflight: &PushInFlight,
    payload: Value,
) -> Result<CommitFilesReceipt, HostError> {
    let raw = match host.call(services::GITHUB, "commit_files", payload).await {
        Ok(val) => val,
        Err(err) if is_pre_publish_error(&err.code) => {
            return Err(HostError::new(
                err.code,
                format!("nothing published, safe to retry: {}", err.message),
            ));
        }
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
        || receipt.tree_sha != inflight.expected_tree_sha
        || receipt.parent_sha != inflight.parent_sha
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
        branch: Some(inflight.branch.clone()),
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

fn build_commit_payload(
    args: &ApprovedPushArgs,
    entries: &[ExportedChangeEntry],
) -> Result<Value, HostError> {
    let (owner, repo) = split_repo(&args.repo)
        .ok_or_else(|| HostError::new("invalid_argument", "repo must be owner/name"))?;
    let mut files = Vec::new();
    let mut deleted_paths = Vec::new();
    for entry in entries {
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
        "branch": args.branch,
        "parent_sha": args.parent_sha,
        "message": args.message,
        "files": files,
        "deleted_paths": deleted_paths,
        "create_branch": args.create_branch,
        "expected_tree_sha": args.expected_tree_sha,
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
