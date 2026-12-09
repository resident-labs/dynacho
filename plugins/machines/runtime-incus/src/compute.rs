use nacho_contracts::agent::{ClearReq, ClearRes};
use nacho_contracts::projects::{GitChangedFile, GitDiffRes, GitStatusRes};
use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, PullChangesRes, RemoteGitDiffReq,
};
use nacho_contracts::ui::{DiffLine, DiffLineKind};
use serde_json::Value;

use crate::activity::{self, Activity};
use crate::api::{
    IncusRuntimeConfig, InstanceRecord, emit_updated, instance_key, load_config, load_instance,
};
use crate::client;
use crate::host::{Gate, Host, HostError, encode};
use crate::manifest::{INSTANCE_KEY_PREFIX, NAMESPACE, RUNTIME_ID};
use crate::{readiness, store};
use crate::tools::shell_quote;

pub(crate) fn map_incus_status(status: &str) -> ComputeState {
    match status.trim().to_ascii_lowercase().as_str() {
        "starting" | "restarting" | "thawing" => ComputeState::Waking,
        "running" => ComputeState::Awake,
        "stopped" | "stopping" | "frozen" | "freezing" => ComputeState::Sleeping,
        _ => ComputeState::None,
    }
}

pub(crate) async fn status<H: Host>(
    host: &H,
    req: ComputeSessionReq,
) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let Some(record) = load_instance(host, &req.session_id).await? else {
        return encode(&empty_status(&req.session_id, &config));
    };
    let remote = client::get_instance(host, &config, &record.instance_name).await?;
    let state = remote
        .as_ref()
        .map_or(ComputeState::None, |inst| map_incus_status(&inst.status));
    let tier = if record.vm { "vm" } else { "container" };
    encode(&ComputeStatus {
        session_id: req.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        state,
        tier: Some(tier.to_owned()),
        instance_size: Some(record.image.clone()),
        detail: Some(format!("Incus {tier} {}", record.instance_name)),
        can_sleep: state == ComputeState::Awake,
        can_pull_changes: false,
    })
}

pub(crate) async fn stop_awake<H: Host>(
    host: &H,
    gate: &Gate,
    observed: &InstanceRecord,
    activity: Activity,
    settle_on_failure: bool,
) -> Option<Result<(), HostError>> {
    let (stopped, saved) = {
        let _hold = gate.hold().await;
        let config = load_config(host).await.ok()?;
        let mut record = load_instance(host, &observed.session_id)
            .await
            .ok()
            .flatten()
            .filter(|current| {
                current.awake
                    && current.instance_name == observed.instance_name
                    && current.created_at == observed.created_at
            })?;
        let stopped = match client::stop_instance(host, &config, &record.instance_name).await {
            Ok(()) => true,
            Err(err) if settle_on_failure && err.code != client::ERR_OPERATION_UNCONFIRMED => false,
            Err(_) => return None,
        };
        record.awake = false;
        let saved = store::put(host, NAMESPACE, &instance_key(&record.session_id), &record).await;
        (stopped, saved)
    };
    if stopped && saved.is_ok() {
        activity::publish(host, &observed.session_id, &activity).await;
        activity::append(host, &observed.session_id, activity).await;
    }
    Some(saved)
}

pub(crate) async fn sleep<H: Host>(
    host: &H,
    gate: &Gate,
    req: ComputeSessionReq,
) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    if let Some(record) = load_instance(host, &req.session_id).await?
        && let Some(Err(err)) =
            stop_awake(host, gate, &record, Activity::Stopped, true).await
    {
        return Err(err);
    }
    emit_updated(host).await?;
    encode(&ComputeStatus {
        session_id: req.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        state: ComputeState::Sleeping,
        tier: Some(config.kind_label().to_owned()),
        instance_size: Some(config.image),
        detail: Some("Incus instance stopped".to_owned()),
        can_sleep: false,
        can_pull_changes: false,
    })
}

pub(crate) async fn sleep_all<H: Host>(host: &H, gate: &Gate) -> Result<u32, HostError> {
    let records: Vec<(String, InstanceRecord)> =
        store::list(host, NAMESPACE, INSTANCE_KEY_PREFIX).await?;
    let mut stopped = 0u32;
    for (_, record) in records {
        if record.awake
            && stop_awake(host, gate, &record, Activity::Stopped, false)
                .await
                .is_some()
        {
            stopped = stopped.saturating_add(1);
        }
    }
    emit_updated(host).await?;
    Ok(stopped)
}

pub(crate) async fn clear<H: Host>(
    host: &H,
    gate: &Gate,
    req: ClearReq,
) -> Result<Value, HostError> {
    {
        let _hold = gate.hold().await;
        if let Some(record) = load_instance(host, &req.session_id).await? {
            readiness::forget(host, &req.session_id).await?;
            let config = load_config(host).await?;
            delete_saved_instance(host, &config, &req.session_id, &record).await?;
            store::delete(host, NAMESPACE, &instance_key(&req.session_id)).await?;
        }
    }
    emit_updated(host).await?;
    encode(&ClearRes {
        session_id: req.session_id,
        cleared: true,
    })
}

async fn delete_saved_instance<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    record: &InstanceRecord,
) -> Result<(), HostError> {
    let name = &record.instance_name;
    if *name != client::instance_name_for_session(session_id) {
        return Err(HostError::new(
            "incus_clear_identity_mismatch",
            "Cannot stop or delete the Incus guest: its saved name does not match the session",
        ));
    }
    if config.base_snapshot.as_deref().is_some_and(|source| {
        let source = source.trim();
        source.split_once('/').map_or(source, |(parent, _)| parent) == name.as_str()
    }) {
        return Err(HostError::new(
            "incus_clear_snapshot_source",
            format!("Cannot delete Incus guest {name}: it is the configured snapshot source"),
        ));
    }
    let stopped = client::stop_instance(host, config, name).await;
    let Some(remote) = client::get_instance(host, config, name).await? else {
        return Ok(());
    };
    if !remote.has_identity(name) || remote.created_at != record.created_at {
        return Err(HostError::new(
            "incus_clear_identity_mismatch",
            format!(
                "Cannot delete Incus guest {name}: its observed identity does not match the recorded guest"
            ),
        ));
    }
    if !remote.status.eq_ignore_ascii_case("stopped") {
        stopped?;
        return Err(HostError::new(
            "incus_clear_not_stopped",
            format!("Cannot delete Incus guest {name}: Incus did not confirm it is stopped"),
        ));
    }
    if client::has_snapshots(host, config, name).await? {
        return Err(HostError::new(
            "incus_clear_has_snapshots",
            format!("Cannot delete Incus guest {name}: it has snapshots"),
        ));
    }
    client::delete_instance(host, config, name).await
}

pub(crate) async fn pull_changes<H: Host>(
    _host: &H,
    _req: ComputeSessionReq,
) -> Result<Value, HostError> {
    encode(&PullChangesRes {
        applied_files: Vec::new(),
        deleted_files: Vec::new(),
        message: Some(
            "Direct pull_changes is not enabled for Incus instances; use git push/pull from the sandbox"
                .to_owned(),
        ),
    })
}

pub(crate) async fn remote_git_status<H: Host>(
    host: &H,
    req: ComputeSessionReq,
) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let Some(record) = load_instance(host, &req.session_id).await? else {
        return encode(&GitStatusRes::default());
    };
    let cmd = "git status --porcelain=v1 -b 2>/dev/null || true";
    let res = client::exec_command(
        host,
        &config,
        &record.instance_name,
        cmd,
        &config.workspace_dir,
    )
    .await?;
    encode(&parse_git_status(&res.stdout))
}

pub(crate) async fn remote_git_diff<H: Host>(
    host: &H,
    req: RemoteGitDiffReq,
) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let Some(record) = load_instance(host, &req.session_id).await? else {
        return encode(&GitDiffRes::default());
    };
    let path_arg = req
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| format!(" -- {}", shell_quote(p)))
        .unwrap_or_default();
    let cmd = format!("git diff{path_arg} 2>/dev/null || true");
    let res = client::exec_command(
        host,
        &config,
        &record.instance_name,
        &cmd,
        &config.workspace_dir,
    )
    .await?;
    encode(&parse_git_diff(req.path.unwrap_or_default(), &res.stdout))
}

fn empty_status(session_id: &str, config: &IncusRuntimeConfig) -> ComputeStatus {
    ComputeStatus {
        session_id: session_id.to_owned(),
        runtime_id: RUNTIME_ID.to_owned(),
        state: ComputeState::None,
        tier: Some(config.kind_label().to_owned()),
        instance_size: Some(config.image.clone()),
        detail: None,
        can_sleep: false,
        can_pull_changes: false,
    }
}

fn parse_git_status(stdout: &str) -> GitStatusRes {
    let mut res = GitStatusRes::default();
    for line in stdout.lines() {
        if let Some(branch) = line.strip_prefix("## ") {
            res.branch = Some(
                branch
                    .split("...")
                    .next()
                    .unwrap_or(branch)
                    .trim()
                    .to_owned(),
            );
            res.is_repo = true;
            continue;
        }
        if line.len() < 4 {
            continue;
        }
        res.is_repo = true;
        let code = line[..2].trim();
        let path = line[3..].trim().to_owned();
        res.files.push(GitChangedFile {
            path,
            status: code.to_owned(),
            additions: 0,
            deletions: 0,
        });
    }
    res
}

fn parse_git_diff(path: String, stdout: &str) -> GitDiffRes {
    let mut additions = 0u32;
    let mut deletions = 0u32;
    let mut lines = Vec::new();
    for line in stdout.lines() {
        let kind = if line.starts_with('+') && !line.starts_with("+++") {
            additions = additions.saturating_add(1);
            DiffLineKind::Add
        } else if line.starts_with('-') && !line.starts_with("---") {
            deletions = deletions.saturating_add(1);
            DiffLineKind::Remove
        } else {
            DiffLineKind::Context
        };
        lines.push(DiffLine {
            kind,
            line_no: None,
            text: line.to_owned(),
        });
    }
    GitDiffRes {
        path,
        additions,
        deletions,
        lines,
    }
}
