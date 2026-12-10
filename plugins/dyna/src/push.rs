use dyna_room::repo::split_repo;
use dyna_session_contracts::ops::{
    self as ops_contract, ClassifyGateSpec, OpCard, OpClass, PreparedToolGate, ToolGateOutcome,
};
use nacho_contracts::tools::InvokeToolRes;
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::attachments::{ExportWorkspaceChangesRes, ExportedChangeEntry};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::hydrate::{
    CheckoutBinding, CheckoutBindingState, NS_PUSH_BINDING, checkout_gate_key, push_binding_key,
    read_branch, session_is_open,
};
use crate::ops;
pub(crate) use crate::push_store::{
    BranchPushState, InFlightState, LiveComputeSession, NS_PUSH_BRANCH, NS_PUSH_INFLIGHT,
    PUSH_OP_KIND, PushInFlight, ReadyBinding, clear_branch_states, count_entries, export_changes,
    has_inflight_for_branch_or_legacy, is_hex_sha, is_pre_publish_error, is_room_owned_branch,
    last_pushed_branch, load_ready_binding, load_ready_binding_for_branch,
    mark_published_best_effort, push_branch_key, record_owned_branch, resolve_commit_message,
    resolve_live_compute, summarize_paths, sweep_session_branch_states, validate_branch,
    validate_exported_entries, validate_repo, verify_binding_workspace,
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
struct PushToolReq {
    repo: String,
    branch: String,
    #[serde(default)]
    message: Option<String>,
}

struct BranchPushBase {
    parent_sha: String,
    base_tree_sha: String,
    last_head_sha: Option<String>,
    create_branch: bool,
}

struct PreparedPush<'a> {
    ready: ReadyBinding,
    base: BranchPushBase,
    live: LiveComputeSession<'a>,
    exported: ExportWorkspaceChangesRes,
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

async fn prepare_push<'a, H: Host + ?Sized>(
    state: &'a RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    req: &PushToolReq,
) -> Result<PreparedPush<'a>, HostError> {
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
    let ready = load_ready_binding_for_branch(host, room_id, session_id, &req.repo, &req.branch).await?;
    let base = resolve_branch_push_base(host, room_id, &ready, &req.branch).await?;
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
    Ok(PreparedPush {
        ready,
        base,
        live,
        exported,
    })
}

fn push_gate_spec(
    prepared: &PreparedPush<'_>,
    branch: &str,
    commit_message: &str,
) -> ClassifyGateSpec {
    let (file_count, delete_count) = count_entries(&prepared.exported.entries);
    let path_summary = summarize_paths(&prepared.exported.entries);
    let short_tree = &prepared.exported.snapshot_tree_sha[..12];
    let mut body = format!("{file_count} file(s), {delete_count} deletion(s), tree {short_tree}");
    if path_summary.omitted > 0 {
        body.push_str(&format!(", +{} more omitted", path_summary.omitted));
    }
    body.push_str(". Approval covers the workspace as of the retry.");
    let mut details = json!({
        "repo": prepared.ready.binding.repo,
        "branch": branch,
        "create_branch": prepared.base.create_branch,
        "parent_sha": prepared.base.parent_sha,
        "snapshot_tree_sha": prepared.exported.snapshot_tree_sha,
        "paths": path_summary.paths,
        "message": commit_message,
    });
    if !path_summary.deleted.is_empty()
        && let Some(map) = details.as_object_mut()
    {
        map.insert("deleted".to_owned(), json!(path_summary.deleted));
    }
    let snapshot = json!({
        "repo": prepared.ready.binding.repo,
        "branch": branch,
        "create_branch": prepared.base.create_branch,
        "parent_sha": prepared.base.parent_sha,
        "base_tree_sha": prepared.base.base_tree_sha,
        "snapshot_tree_sha": prepared.exported.snapshot_tree_sha,
        "message": commit_message,
    })
    .to_string();
    ClassifyGateSpec {
        kind: PUSH_OP_KIND.to_owned(),
        class: OpClass::Delegated,
        summary: format!(
            "push {short_tree} ({file_count} file(s), {delete_count} deletion(s)) to {}:{branch}",
            prepared.ready.binding.repo
        ),
        card: Some(OpCard {
            title: format!("Push to {} ({branch})", prepared.ready.binding.repo),
            body,
            details,
        }),
        snapshot: Some(snapshot),
    }
}

pub(crate) async fn push_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let req: PushToolReq = decode(arguments.clone())?;
    validate_repo(&req.repo)?;
    validate_branch(&req.branch)?;
    let gate_key = checkout_gate_key(session_id, &req.repo);
    let _hold = state.gate(&gate_key).hold_owned().await;
    let prepared = prepare_push(state, host, room_id, session_id, &req).await?;
    if prepared.exported.entries.is_empty() {
        let output = json!({
            "ok": true,
            "status": "nothing_to_push",
            "repo": prepared.ready.binding.repo,
            "branch": req.branch,
        });
        return Ok(crate::tools::ok_tool("nothing to push", output.to_string()));
    }
    validate_exported_entries(&prepared.exported.entries)?;
    let commit_message =
        resolve_commit_message(req.message.as_deref(), &prepared.exported.commit_subjects);
    // Ops may call back into room/session services. Hold only the checkout gate,
    // not the room gate, and do not reserve an intent unless Ops explicitly allows.
    let gate = PreparedToolGate {
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        tool_name: dyna_room::tools::PUSH_TOOL.to_owned(),
        arguments,
        gate: push_gate_spec(&prepared, &req.branch, &commit_message),
    };
    match call_json(host, ops_contract::SERVICE, ops_contract::METHOD_GATE_PREPARED, &gate).await? {
        ToolGateOutcome::Halt(result) => return Ok(result),
        ToolGateOutcome::Allow => {}
    }
    let payload = build_commit_payload(&prepared, &req.branch, &commit_message)?;
    let branch_key = push_branch_key(session_id, &prepared.ready.binding.repo, &req.branch);
    let mut inflight = reserve_inflight_under_room_gate(
        state,
        host,
        (room_id, session_id, &req.branch, &branch_key),
        &prepared,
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
    let output =
        finish_verified_publish(state, host, &branch_key, (&inflight, &receipt.commit_sha)).await?;
    Ok(crate::tools::ok_tool("push completed", output.to_string()))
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

async fn record_inflight_ownership<H: Host + ?Sized>(
    host: &H,
    inflight: &PushInFlight,
) -> Result<(), HostError> {
    record_owned_branch(
        host,
        &inflight.room_id,
        &inflight.session_id,
        &inflight.repo,
        &inflight.branch,
    )
    .await
    .map_err(|err| {
        HostError::new(
            "published_unreconciled",
            format!("saving owned branch record failed: {}", err.message),
        )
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
    if matches!(outcome, IntentOutcome::Adopted(_)) {
        record_inflight_ownership(host, &inflight).await?;
    }
    if !is_open {
        let binding_key = push_binding_key(&inflight.session_id, &inflight.repo);
        let branch_key = push_branch_key(&inflight.session_id, &inflight.repo, &inflight.branch);
        store::del_kv(host, NS_PUSH_BRANCH, &branch_key).await?;
        store::del_kv(host, crate::push_store::NS_PUSH_LAST_BRANCH, &binding_key).await?;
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

fn branch_diverged_error(branch: &str, remote: Option<&str>, base: &str) -> HostError {
    let remote = remote.unwrap_or("unknown");
    HostError::new(
        "push_conflict",
        format!(
            "branch '{branch}' is at {remote}, while this checkout is based on {base}; if '{branch}' is a branch recorded in this room, its owner or an authorized ancestor can start a fresh session on it with session start branch (include repo in approval-required or multi-repo rooms); the handoff transfers ownership and hydrates from the remote, so reapply pending edits there. Otherwise push to a new unused topic under your own bound branch"
        ),
    )
}

async fn resolve_branch_push_base<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    ready: &ReadyBinding,
    branch: &str,
) -> Result<BranchPushBase, HostError> {
    let (owner, repo_name) = split_repo(&ready.binding.repo)
        .ok_or_else(|| HostError::new("invalid_argument", "repo must be owner/name"))?;
    let target_tip = read_branch(host, owner, repo_name, Some(branch)).await?;
    let create_branch = !target_tip.exists;
    let branch_key = push_branch_key(&ready.binding.session_id, &ready.binding.repo, branch);
    if let Some(prev) = store::get_kv::<_, BranchPushState>(host, NS_PUSH_BRANCH, &branch_key).await? {
        if target_tip.exists && target_tip.commit_sha.as_deref() != Some(prev.commit_sha.as_str()) {
            return Err(branch_diverged_error(
                branch,
                target_tip.commit_sha.as_deref(),
                &prev.commit_sha,
            ));
        }
        return Ok(BranchPushBase {
            parent_sha: prev.commit_sha,
            base_tree_sha: prev.tree_sha,
            last_head_sha: prev.last_head_sha,
            create_branch,
        });
    }
    if target_tip.exists {
        if branch != ready.binding.branch
            && !is_room_owned_branch(
                host,
                room_id,
                &ready.binding.session_id,
                &ready.binding.repo,
                branch,
            )
            .await?
        {
            return Err(HostError::new(
                "branch_not_owned",
                format!(
                    "pick a new {}-<topic> name; this room does not own branch '{branch}'",
                    ready.binding.branch
                ),
            ));
        }
        if target_tip.commit_sha.as_deref() != Some(ready.github_parent_sha.as_str())
            || target_tip.tree_sha.as_deref() != Some(ready.expected_base_tree_sha.as_str())
        {
            return Err(branch_diverged_error(
                branch,
                target_tip.commit_sha.as_deref(),
                &ready.github_parent_sha,
            ));
        }
    }
    Ok(BranchPushBase {
        parent_sha: ready.github_parent_sha.clone(),
        base_tree_sha: ready.expected_base_tree_sha.clone(),
        last_head_sha: ready.last_head_sha.clone(),
        create_branch,
    })
}

async fn reserve_inflight_under_room_gate<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str, &str, &str),
    prepared: &PreparedPush<'_>,
) -> Result<PushInFlight, HostError> {
    let (room_id, session_id, branch, branch_key) = ids;
    let repo = &prepared.ready.binding.repo;
    let _room = state.gate(&store::room_key(room_id)).hold_owned().await;
    if !session_is_open(host, room_id, session_id).await? {
        return Err(HostError::new("session_closed", "session is closed"));
    }
    require_room_repo(host, room_id, repo).await?;
    let fresh =
        load_ready_binding(host, (room_id, session_id), &prepared.live.workspace_id, repo, branch).await?;
    if has_inflight_for_branch_or_legacy(host, session_id, repo, branch).await? {
        return Err(HostError::new(
            "published_unreconciled",
            "an earlier push intent is still unsettled",
        ));
    }
    let (files_committed, files_deleted) = count_entries(&prepared.exported.entries);
    let inflight = PushInFlight {
        nonce: store::generate_id("push")?,
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        provider_id: prepared.live.provider_id.clone(),
        service: prepared.live.service.clone(),
        workspace_id: prepared.live.workspace_id.clone(),
        generation: prepared.live.generation.clone(),
        repo_subpath: Some(fresh.binding.repo_subpath.clone()),
        repo: fresh.binding.repo.clone(),
        branch: branch.to_owned(),
        create_branch: prepared.base.create_branch,
        parent_sha: prepared.base.parent_sha.clone(),
        expected_tree_sha: prepared.exported.snapshot_tree_sha.clone(),
        head_sha: prepared.exported.head_sha.clone(),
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
    record_inflight_ownership(host, inflight).await?;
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

fn build_commit_payload(
    prepared: &PreparedPush<'_>,
    branch: &str,
    message: &str,
) -> Result<Value, HostError> {
    let (owner, repo) = split_repo(&prepared.ready.binding.repo)
        .ok_or_else(|| HostError::new("invalid_argument", "repo must be owner/name"))?;
    let mut files = Vec::new();
    let mut deleted_paths = Vec::new();
    for entry in &prepared.exported.entries {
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
        "branch": branch,
        "parent_sha": prepared.base.parent_sha,
        "message": message,
        "files": files,
        "deleted_paths": deleted_paths,
        "create_branch": prepared.base.create_branch,
        "expected_tree_sha": prepared.exported.snapshot_tree_sha,
    }))
}

pub(crate) async fn require_room_repo<H: Host + ?Sized>(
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
