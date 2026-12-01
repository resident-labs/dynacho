use nacho_contracts::runtime::{ComputeSessionReq, ComputeState, ComputeStatus, RemoteGitDiffReq};
use serde_json::Value;

use crate::api::{emit_updated, load_box, load_config, release_reservation};
use crate::client;
use crate::host::{Gate, Host, HostError, encode};
use crate::manifest::{BOX_KEY_PREFIX, NAMESPACE, RUNTIME_ID};
use crate::podman;
use crate::store;
use crate::sync;
use crate::tunnel;

pub(crate) async fn status<H: Host>(
    host: &H,
    request: ComputeSessionReq,
) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let Some(record) = load_box(host, &request.session_id).await? else {
        return encode(&ComputeStatus {
            session_id: request.session_id,
            runtime_id: RUNTIME_ID.to_owned(),
            state: ComputeState::None,
            tier: Some("container".to_owned()),
            instance_size: Some(format!(
                "{}m CPU / {}MB",
                config.cpu_milli, config.memory_mb
            )),
            detail: None,
            can_sleep: false,
            can_pull_changes: false,
        });
    };
    let status = podman::inspect_status(host, &record.host_id, &record.container_name).await;
    let state = match status.as_deref() {
        Some("running") => ComputeState::Awake,
        Some("exited" | "stopped" | "created") => ComputeState::Sleeping,
        _ => ComputeState::None,
    };
    encode(&ComputeStatus {
        session_id: request.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        state,
        tier: Some("container".to_owned()),
        instance_size: Some(format!(
            "{}m CPU / {}MB",
            config.cpu_milli, config.memory_mb
        )),
        detail: Some(format!("{} on {}", record.container_name, record.host_id)),
        can_sleep: state == ComputeState::Awake,
        can_pull_changes: state == ComputeState::Awake,
    })
}

pub(crate) async fn sleep<H: Host>(
    host: &H,
    gate: &Gate,
    request: ComputeSessionReq,
) -> Result<Value, HostError> {
    if let Some(record) = load_box(host, &request.session_id).await? {
        if let (Some(target), Some(ctl)) = (record.ssh_target.as_deref(), record.ctl_socket.as_deref())
        {
            tunnel::close_tunnel(host, target, ctl).await;
        }
        let _ = podman::stop_container(host, &record.host_id, &record.container_name).await;
        release_reservation(host, &record.reservation_id).await;
        let _hold = gate.hold().await;
        if let Some(mut current) = load_box(host, &request.session_id).await? {
            current.ctl_socket = None;
            current.proxy_local_port = None;
            current.proxy_remote_port = None;
            current.extra_forwards.clear();
            store::put(
                host,
                NAMESPACE,
                &format!("{BOX_KEY_PREFIX}{}", current.session_id),
                &current,
            )
            .await?;
        }
    }
    emit_updated(host).await?;
    encode(&ComputeStatus {
        session_id: request.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        state: ComputeState::Sleeping,
        tier: Some("container".to_owned()),
        instance_size: None,
        detail: Some("Container stopped".to_owned()),
        can_sleep: false,
        can_pull_changes: false,
    })
}

pub(crate) async fn pull_changes<H: Host>(
    host: &H,
    request: ComputeSessionReq,
) -> Result<Value, HostError> {
    let Some(record) = load_box(host, &request.session_id).await? else {
        return Err(HostError::new(
            "box_not_found",
            "No Podman box exists for this session",
        ));
    };
    let status = podman::inspect_status(host, &record.host_id, &record.container_name).await;
    if status.as_deref() != Some("running") {
        return Err(HostError::new(
            "box_not_awake",
            "Podman box is not running; wake it before pulling changes",
        ));
    }
    let res = sync::pull_changes(host, &record, &request.session_id).await?;
    emit_updated(host).await?;
    encode(&res)
}

pub(crate) async fn remote_git_status<H: Host>(
    host: &H,
    request: ComputeSessionReq,
) -> Result<Value, HostError> {
    let Some(record) = load_box(host, &request.session_id).await? else {
        return encode(&nacho_contracts::projects::GitStatusRes::default());
    };
    encode(
        &client::remote_git_status(host, record.local_port, &record.token, &request.session_id)
            .await,
    )
}

pub(crate) async fn remote_git_diff<H: Host>(
    host: &H,
    request: RemoteGitDiffReq,
) -> Result<Value, HostError> {
    let Some(record) = load_box(host, &request.session_id).await? else {
        return encode(&nacho_contracts::projects::GitDiffRes::default());
    };
    encode(
        &client::remote_git_diff(
            host,
            record.local_port,
            &record.token,
            &request.session_id,
            request.path,
        )
        .await,
    )
}
