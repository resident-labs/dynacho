use nacho_contracts::agent::{ResumeReq, RunTurnReq, TurnRes};
use dyna_compute_hosts_contracts::{
    HostReservation, ReleaseHostReq, RenewHostReq, ReserveHostReq, ReserveWorkload,
};
use nacho_contracts::runtime::{
    ComputeSessionReq, ComputeState, ComputeStatus, RegisterRuntimeReq, RemoteGitDiffReq,
    RuntimeReadiness, RuntimeTarget, UnregisterRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use std::collections::BTreeMap;

use crate::cancel;
use crate::client;
use crate::customizer::{self, BoxCustomization};
use crate::host::{Gate, Host, HostError, call_json, call_void, decode, encode};
use crate::launch::{self, BoxState, LaunchPlan};
use crate::manifest::{
    BOX_KEY_PREFIX, CONFIG_KEY, ID, LOCAL_HOST_ID, NAMESPACE, RUNTIME_ID, SERVICE,
    SSH_PROVIDER_SERVICE,
};
use crate::podman::{self, RunContainerParams};
use crate::store;
use crate::sweep;
use crate::sync;
use crate::tunnel::{self, RetryTunnelParams};

const RESERVATION_TTL_SECS: u64 = 300;

fn default_image() -> String {
    "localhost/nacho-box:latest".to_owned()
}

fn default_cpu_milli() -> u32 {
    2000
}

fn default_memory_mb() -> u64 {
    4096
}

fn default_pids_limit() -> u32 {
    512
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PodmanRuntimeConfig {
    #[serde(default = "default_image")]
    pub image: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default = "default_cpu_milli")]
    pub cpu_milli: u32,
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u64,
    #[serde(default = "default_pids_limit")]
    pub pids_limit: u32,
}

impl Default for PodmanRuntimeConfig {
    fn default() -> Self {
        Self {
            image: default_image(),
            host_id: None,
            cpu_milli: default_cpu_milli(),
            memory_mb: default_memory_mb(),
            pids_limit: default_pids_limit(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoxRecord {
    pub session_id: String,
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    pub container_name: String,
    pub volume_name: String,
    pub reservation_id: String,
    pub token: String,
    pub remote_port: u16,
    pub local_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctl_socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_local_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_remote_port: Option<u16>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_forwards: BTreeMap<String, (u16, u16)>,
    #[serde(default)]
    pub workspace_bound: bool,
    #[serde(default)]
    pub state: BoxState,
    #[serde(default)]
    pub launched_at_ms: u64,
}

#[derive(Debug, Deserialize)]
struct TargetRes {
    #[serde(default)]
    ssh_target: Option<String>,
}

pub(crate) async fn mount<H: Host>(host: &H, gate: &Gate) -> Result<(), HostError> {
    let config = load_config(host).await?;
    register_target(host, &config).await?;
    let _ = sweep::ensure_instance_id(host, gate).await;
    let _ = sweep::sweep_orphans(host, gate).await;
    sweep::schedule_sweep(host).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    sweep::cancel_sweep(host).await;
    let req = UnregisterRuntimeReq {
        id: RUNTIME_ID.to_owned(),
    };
    let _ = call_void(host, services::RUNTIMES, "unregister", &req).await;
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

#[derive(Clone, Copy)]
struct WakeCtx<'a> {
    gate: &'a Gate,
    existing: Option<&'a BoxRecord>,
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    gate: &Gate,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    let CallMeta { service, method } = meta;
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "configure" => configure(host, decode(input)?).await,
        "disconnect" => disconnect(host).await,
        "register_customizer" => customizer::register(host, gate, decode(input)?).await,
        "unregister_customizer" => customizer::unregister(host, gate, decode(input)?).await,
        "ui_action" => ui_action(host, decode(input)?).await,
        "run_turn" => run_turn(host, gate, decode(input)?).await,
        "resume" => resume(host, gate, decode(input)?).await,
        "cancel_turn" => cancel::cancel_turn(host, decode(input)?).await,
        "compute_status" => compute_status(host, decode(input)?).await,
        "sleep_compute" => sleep_compute(host, gate, decode(input)?).await,
        "pull_changes" => pull_changes(host, decode(input)?).await,
        "remote_git_status" => remote_git_status(host, decode(input)?).await,
        "remote_git_diff" => remote_git_diff(host, decode(input)?).await,
        "box_stats" => crate::stats::box_stats(host, decode(input)?).await,
        _ => Err(unknown(SERVICE, method)),
    }
}

async fn ui_action<H: Host>(host: &H, request: UiActionReq) -> Result<Value, HostError> {
    match request.action_id.as_str() {
        "configure" => {
            let cfg = if request.payload.is_null() {
                load_config(host).await?
            } else {
                decode(request.payload)?
            };
            configure(host, cfg).await
        }
        "disconnect" => disconnect(host).await,
        other => encode(&UiActionRes {
            ok: false,
            message: Some(format!("unsupported action {other}")),
            data: Value::Null,
        }),
    }
}

async fn configure<H: Host>(host: &H, config: PodmanRuntimeConfig) -> Result<Value, HostError> {
    let image = config.image.trim();
    if image.is_empty()
        || image.starts_with('-')
        || image.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        || config.cpu_milli == 0
        || config.memory_mb == 0
        || config.pids_limit == 0
    {
        return Err(HostError::new(
            "invalid_config",
            "image must be valid without leading '-' or whitespace, and cpu_milli/memory_mb/pids_limit must be positive",
        ));
    }
    let config = PodmanRuntimeConfig {
        image: image.to_owned(),
        ..config
    };
    store::put(host, NAMESPACE, CONFIG_KEY, &config).await?;
    register_target(host, &config).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some(format!("Configured Podman runtime ({})", config.image)),
        data: encode(&config)?,
    })
}

async fn disconnect<H: Host>(host: &H) -> Result<Value, HostError> {
    let _ = store::delete(host, NAMESPACE, CONFIG_KEY).await;
    let defaults = PodmanRuntimeConfig::default();
    register_target(host, &defaults).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some("Reset Podman runtime configuration to defaults".to_owned()),
        data: Value::Null,
    })
}

async fn run_turn<H: Host>(
    host: &H,
    gate: &Gate,
    mut request: RunTurnReq,
) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    begin_turn_local(host, &request).await?;
    let record = match ensure_box_ready(
        host,
        gate,
        &config,
        &request.session_id,
        request.model_config.base_url.as_deref(),
    )
    .await
    {
        Ok(record) => record,
        Err(error) => {
            finish_turn_local(host, &request.session_id).await;
            record_turn_error(host, &request.session_id, &error).await?;
            return Err(error);
        }
    };
    renew_reservation(host, &record.reservation_id).await;
    sync::sync_project_workspace(host, &record, &request.session_id).await;
    rewrite_model_url(&mut request, &record);
    let result = client::post_stream(
        host,
        record.local_port,
        &record.token,
        &request.session_id,
        &request,
    )
    .await;
    renew_reservation(host, &record.reservation_id).await;
    finish_turn_local(host, &request.session_id).await;
    client::sync_remote_events(host, record.local_port, &record.token, &request.session_id).await;
    match result {
        Ok(response) => {
            emit_updated(host).await?;
            encode(&response)
        }
        Err(error) => {
            record_turn_error(host, &request.session_id, &error).await?;
            Err(error)
        }
    }
}

async fn resume<H: Host>(host: &H, gate: &Gate, request: ResumeReq) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let record = ensure_box_ready(host, gate, &config, &request.session_id, None).await?;
    renew_reservation(host, &record.reservation_id).await;
    let url = client::box_endpoint(record.local_port, &request.session_id, "resume");
    let response: TurnRes = client::post_json(host, &record.token, &url, &request).await?;
    renew_reservation(host, &record.reservation_id).await;
    client::sync_remote_events(host, record.local_port, &record.token, &request.session_id).await;
    emit_updated(host).await?;
    encode(&response)
}

async fn compute_status<H: Host>(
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

async fn sleep_compute<H: Host>(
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

async fn pull_changes<H: Host>(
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

async fn remote_git_status<H: Host>(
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

async fn remote_git_diff<H: Host>(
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

async fn ensure_box_ready<H: Host>(
    host: &H,
    gate: &Gate,
    config: &PodmanRuntimeConfig,
    session_id: &str,
    model_base_url: Option<&str>,
) -> Result<BoxRecord, HostError> {
    let existing = load_box(host, session_id).await?;
    let reservation = reserve_host(host, config, existing.as_ref(), session_id).await?;
    let plan = match plan_launch(host, gate, session_id, existing.as_ref(), &reservation).await {
        Ok(plan) => plan,
        Err(err) => {
            if err.code != "box_launch_conflict" {
                release_reservation(host, &reservation.reservation_id).await;
            }
            return Err(err);
        }
    };
    let ctx = WakeCtx {
        gate,
        existing: existing.as_ref(),
    };
    let result = launch_box(host, ctx, config, &plan, model_base_url).await;
    if result.is_err() && existing.is_none() {
        launch::clear_launching(host, gate, session_id).await;
    }
    result
}

async fn launch_box<H: Host>(
    host: &H,
    ctx: WakeCtx<'_>,
    config: &PodmanRuntimeConfig,
    plan: &LaunchPlan,
    model_base_url: Option<&str>,
) -> Result<BoxRecord, HostError> {
    let LaunchPlan {
        session_id,
        reservation,
        ssh_target,
        name,
        owner_id,
        token,
    } = plan;
    let customization = customizer::collect(host, session_id, &reservation.host_id).await;
    let extra_local_forwards = customizer::extract_local_forwards(&customization);
    let params = RunContainerParams {
        host_id: &reservation.host_id,
        session_id,
        owner_id,
        container_name: name,
        volume_name: name,
        image: &config.image,
        token,
        cpu_milli: config.cpu_milli,
        memory_mb: config.memory_mb,
        pids_limit: config.pids_limit,
        extra_env: &customization.env,
        extra_mounts: &customization.mounts,
    };
    let (remote_port, started_by_us) =
        start_and_discover(host, &params, &reservation.reservation_id).await?;
    let transport_input = TransportInput {
        session_id,
        host_id: &reservation.host_id,
        ssh_target: ssh_target.clone(),
        container_name: name,
        reservation_id: &reservation.reservation_id,
        token,
        remote_port,
        loopback_port: model_base_url.and_then(tunnel::parse_loopback_url).map(|(p, _)| p),
        extra_local_forwards: &extra_local_forwards,
    };
    finalize_wake(host, ctx, transport_input, &customization, started_by_us).await
}

async fn plan_launch<H: Host>(
    host: &H,
    gate: &Gate,
    session_id: &str,
    existing: Option<&BoxRecord>,
    reservation: &HostReservation,
) -> Result<LaunchPlan, HostError> {
    let ssh_target = resolve_ssh_target(host, &reservation.host_id).await?;
    let name = existing.map_or_else(
        || podman::container_name(session_id),
        |rec| rec.container_name.clone(),
    );
    let (owner_id, token) = resolve_box_identity(host, gate, existing).await?;
    let plan = LaunchPlan {
        session_id: session_id.to_owned(),
        reservation: reservation.clone(),
        ssh_target,
        name,
        owner_id,
        token,
    };
    match existing {
        None => launch::write_ahead_launching(host, gate, &plan).await?,
        Some(rec) if rec.state == BoxState::Launching => {
            launch::refresh_launching(host, gate, session_id).await?;
        }
        Some(_) => {}
    }
    Ok(plan)
}

async fn resolve_box_identity<H: Host>(
    host: &H,
    gate: &Gate,
    existing: Option<&BoxRecord>,
) -> Result<(String, String), HostError> {
    let owner_id = sweep::ensure_instance_id(host, gate).await?;
    let token = match existing {
        Some(rec) => rec.token.clone(),
        None => podman::generate_token(host).await?,
    };
    Ok((owner_id, token))
}

async fn finalize_wake<H: Host>(
    host: &H,
    ctx: WakeCtx<'_>,
    input: TransportInput<'_>,
    customization: &BoxCustomization,
    started_by_us: bool,
) -> Result<BoxRecord, HostError> {
    let WakeCtx { gate, existing } = ctx;
    let host_id = input.host_id.to_owned();
    let container_name = input.container_name.to_owned();
    let reservation_id = input.reservation_id.to_owned();
    let session_id = input.session_id.to_owned();
    let mut record = match build_transport(host, existing, input).await {
        Ok(rec) => rec,
        Err(err) => {
            cleanup_failed_wake(host, &host_id, &container_name, &reservation_id, started_by_us)
                .await;
            return Err(err);
        }
    };
    if let Err(err) = client::wait_ready(host, record.local_port, &record.token, &session_id).await
    {
        close_record_tunnel(host, &record).await;
        cleanup_failed_wake(host, &host_id, &container_name, &reservation_id, started_by_us).await;
        return Err(err);
    }
    if let Err(err) = save_box(host, gate, &record).await {
        close_record_tunnel(host, &record).await;
        cleanup_failed_wake(host, &host_id, &container_name, &reservation_id, started_by_us).await;
        return Err(err);
    }
    if !record.workspace_bound {
        match client::bind_workspace(host, record.local_port, &record.token, &session_id).await {
            Ok(()) => {
                record.workspace_bound = true;
                let _ = save_box(host, gate, &record).await;
            }
            Err(err) => host.log(
                "warn",
                &format!(
                    "binding the workspace of {session_id} failed: {}: {}",
                    err.code, err.message
                ),
            ),
        }
    }
    if !customization.plugins.is_empty() {
        let remote_ports: BTreeMap<String, u16> = record
            .extra_forwards
            .iter()
            .map(|(k, &(_, remote_p))| (k.clone(), remote_p))
            .collect();
        let urls = customizer::resolve_forward_urls(
            customization,
            &remote_ports,
            record.ssh_target.is_some(),
        );
        let plugins = customizer::substitute_plugins(&customization.plugins, &urls);
        client::apply_box_plugins(host, record.local_port, &record.token, &session_id, &plugins)
            .await?;
    }
    Ok(record)
}

async fn close_record_tunnel<H: Host>(host: &H, record: &BoxRecord) {
    if let (Some(target), Some(ctl)) = (record.ssh_target.as_deref(), record.ctl_socket.as_deref())
    {
        tunnel::close_tunnel(host, target, ctl).await;
    }
}

async fn cleanup_failed_wake<H: Host>(
    host: &H,
    host_id: &str,
    container_name: &str,
    reservation_id: &str,
    started_by_us: bool,
) {
    if started_by_us {
        let _ = podman::stop_container(host, host_id, container_name).await;
    }
    release_reservation(host, reservation_id).await;
}

async fn reserve_host<H: Host>(
    host: &H,
    config: &PodmanRuntimeConfig,
    existing: Option<&BoxRecord>,
    session_id: &str,
) -> Result<HostReservation, HostError> {
    let requested_host = existing
        .map(|rec| rec.host_id.clone())
        .or_else(|| config.host_id.clone());
    call_json(
        host,
        dyna_compute_hosts_contracts::COMPUTE_HOSTS,
        "reserve",
        &ReserveHostReq {
            reservation_id: format!("podman:{session_id}"),
            host_id: requested_host,
            cpu_milli: config.cpu_milli,
            memory_mb: config.memory_mb,
            ttl_secs: Some(RESERVATION_TTL_SECS),
            workload: ReserveWorkload::Agents,
        },
    )
    .await
}

async fn renew_reservation<H: Host>(host: &H, reservation_id: &str) {
    let _ = call_void(
        host,
        dyna_compute_hosts_contracts::COMPUTE_HOSTS,
        "renew",
        &RenewHostReq {
            reservation_id: reservation_id.to_owned(),
            ttl_secs: Some(RESERVATION_TTL_SECS),
        },
    )
    .await;
}

async fn start_and_discover<H: Host>(
    host: &H,
    params: &RunContainerParams<'_>,
    reservation_id: &str,
) -> Result<(u16, bool), HostError> {
    let started_by_us = match ensure_container_running(host, params).await {
        Ok(started) => started,
        Err(err) => {
            release_reservation(host, reservation_id).await;
            return Err(err);
        }
    };
    match podman::discover_port(host, params.host_id, params.container_name).await {
        Ok(port) => Ok((port, started_by_us)),
        Err(err) => {
            cleanup_failed_wake(
                host,
                params.host_id,
                params.container_name,
                reservation_id,
                started_by_us,
            )
            .await;
            Err(err)
        }
    }
}

struct TransportInput<'a> {
    session_id: &'a str,
    host_id: &'a str,
    ssh_target: Option<String>,
    container_name: &'a str,
    reservation_id: &'a str,
    token: &'a str,
    remote_port: u16,
    loopback_port: Option<u16>,
    extra_local_forwards: &'a BTreeMap<String, u16>,
}

async fn build_transport<H: Host>(
    host: &H,
    existing: Option<&BoxRecord>,
    input: TransportInput<'_>,
) -> Result<BoxRecord, HostError> {
    let workspace_bound = existing.is_some_and(|rec| rec.workspace_bound);
    let Some(target) = input.ssh_target.clone() else {
        return Ok(build_local_record(&input, workspace_bound));
    };
    build_ssh_record(host, existing, &target, &input, workspace_bound).await
}

fn build_local_record(input: &TransportInput<'_>, workspace_bound: bool) -> BoxRecord {
    let extra_forwards = input
        .extra_local_forwards
        .iter()
        .map(|(name, &port)| (name.clone(), (port, port)))
        .collect();
    BoxRecord {
        session_id: input.session_id.to_owned(),
        host_id: input.host_id.to_owned(),
        ssh_target: None,
        container_name: input.container_name.to_owned(),
        volume_name: input.container_name.to_owned(),
        reservation_id: input.reservation_id.to_owned(),
        token: input.token.to_owned(),
        remote_port: input.remote_port,
        local_port: input.remote_port,
        ctl_socket: None,
        proxy_local_port: input.loopback_port,
        proxy_remote_port: input.loopback_port,
        extra_forwards,
        workspace_bound,
        state: BoxState::Ready,
        launched_at_ms: 0,
    }
}

fn forwards_match(
    existing: &BTreeMap<String, (u16, u16)>,
    requested: &BTreeMap<String, u16>,
) -> bool {
    existing.len() == requested.len()
        && requested
            .iter()
            .all(|(k, &local_p)| existing.get(k).is_some_and(|&(lp, _)| lp == local_p))
}

async fn build_ssh_record<H: Host>(
    host: &H,
    existing: Option<&BoxRecord>,
    target: &str,
    input: &TransportInput<'_>,
    workspace_bound: bool,
) -> Result<BoxRecord, HostError> {
    let ctl = tunnel::ctl_socket_path(input.container_name);
    let reuse = existing.filter(|rec| {
        rec.remote_port == input.remote_port
            && rec.proxy_local_port == input.loopback_port
            && forwards_match(&rec.extra_forwards, input.extra_local_forwards)
            && rec.ctl_socket.as_deref() == Some(ctl.as_str())
            && rec.local_port != 0
    });
    let ports = if let Some(rec) = reuse
        && tunnel::is_tunnel_alive(host, target, &ctl).await
    {
        tunnel::TunnelPorts {
            local_port: rec.local_port,
            proxy_remote_port: rec.proxy_remote_port,
            extra_remote_ports: rec.extra_forwards.iter().map(|(k, &(_, rp))| (k.clone(), rp)).collect(),
        }
    } else {
        tunnel::open_tunnel_with_retry(
            host,
            &RetryTunnelParams {
                ssh_target: target,
                ctl_socket: &ctl,
                session_id: input.session_id,
                remote_port: input.remote_port,
                loopback_port: input.loopback_port,
                extra_local_forwards: input.extra_local_forwards,
            },
        )
        .await?
    };
    let extra_forwards = input
        .extra_local_forwards
        .iter()
        .filter_map(|(k, &lp)| ports.extra_remote_ports.get(k).map(|&rp| (k.clone(), (lp, rp))))
        .collect();
    Ok(BoxRecord {
        session_id: input.session_id.to_owned(),
        host_id: input.host_id.to_owned(),
        ssh_target: Some(target.to_owned()),
        container_name: input.container_name.to_owned(),
        volume_name: input.container_name.to_owned(),
        reservation_id: input.reservation_id.to_owned(),
        token: input.token.to_owned(),
        remote_port: input.remote_port,
        local_port: ports.local_port,
        ctl_socket: Some(ctl),
        proxy_local_port: input.loopback_port,
        proxy_remote_port: ports.proxy_remote_port,
        extra_forwards,
        workspace_bound,
        state: BoxState::Ready,
        launched_at_ms: 0,
    })
}

async fn ensure_container_running<H: Host>(
    host: &H,
    params: &RunContainerParams<'_>,
) -> Result<bool, HostError> {
    match podman::inspect_status(host, params.host_id, params.container_name)
        .await
        .as_deref()
    {
        Some("running") => Ok(false),
        Some("exited" | "stopped" | "created") => {
            podman::start_container(host, params.host_id, params.container_name).await?;
            Ok(true)
        }
        Some(_) => {
            let _ = podman::force_remove(host, params.host_id, params.container_name).await;
            podman::run_container(host, params).await?;
            Ok(true)
        }
        None => {
            podman::run_container(host, params).await?;
            Ok(true)
        }
    }
}

async fn resolve_ssh_target<H: Host>(host: &H, host_id: &str) -> Result<Option<String>, HostError> {
    if host_id == LOCAL_HOST_ID {
        return Ok(None);
    }
    let res: TargetRes = call_json(
        host,
        SSH_PROVIDER_SERVICE,
        "get_target",
        &json!({ "host_id": host_id }),
    )
    .await?;
    res.ssh_target.map(Some).ok_or_else(|| {
        HostError::new(
            "ssh_target_missing",
            format!("no SSH target configured for compute host {host_id}"),
        )
    })
}

async fn release_reservation<H: Host>(host: &H, reservation_id: &str) {
    let _ = call_void(
        host,
        dyna_compute_hosts_contracts::COMPUTE_HOSTS,
        "release",
        &ReleaseHostReq {
            reservation_id: reservation_id.to_owned(),
        },
    )
    .await;
}

fn rewrite_model_url(request: &mut RunTurnReq, record: &BoxRecord) {
    let Some(base_url) = request.model_config.base_url.as_deref() else {
        return;
    };
    let Some(target_port) = record.proxy_remote_port else {
        return;
    };
    if let Some(rewritten) = tunnel::rewrite_loopback_url(base_url, target_port) {
        request.model_config.base_url = Some(rewritten);
    }
}

async fn begin_turn_local<H: Host>(host: &H, request: &RunTurnReq) -> Result<(), HostError> {
    let payload = if request.images.is_empty() {
        json!({ "role": "user", "content": request.prompt })
    } else {
        json!({ "role": "user", "content": request.prompt, "images": request.images })
    };
    let user_event = AppendEventReq {
        session_id: request.session_id.clone(),
        kind: "user_message".to_owned(),
        payload,
    };
    let _ = call_void(host, services::SESSION, "append_event", &user_event).await;
    set_loop_running(host, &request.session_id, true).await;
    emit_updated(host).await
}

async fn finish_turn_local<H: Host>(host: &H, session_id: &str) {
    let _ = store::delete(host, "loop_stream", session_id).await;
    let _ = store::delete(host, "exec_stream", session_id).await;
    set_loop_running(host, session_id, false).await;
}

async fn set_loop_running<H: Host>(host: &H, session_id: &str, running: bool) {
    let status = json!({
        "running": running,
        "cancel": false,
        "step": 0,
        "detail": if running { Some("Podman") } else { None }
    });
    let _ = store::put(host, "loop_status", session_id, &status).await;
}

async fn record_turn_error<H: Host>(
    host: &H,
    session_id: &str,
    error: &HostError,
) -> Result<(), HostError> {
    let err_event = AppendEventReq {
        session_id: session_id.to_owned(),
        kind: "error".to_owned(),
        payload: json!({ "role": "system", "content": error.message }),
    };
    let _ = call_void(host, services::SESSION, "append_event", &err_event).await;
    emit_updated(host).await
}

pub(crate) async fn load_config<H: Host>(host: &H) -> Result<PodmanRuntimeConfig, HostError> {
    Ok(store::get(host, NAMESPACE, CONFIG_KEY)
        .await?
        .unwrap_or_default())
}

pub(crate) async fn load_box<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<BoxRecord>, HostError> {
    store::get(host, NAMESPACE, &format!("{BOX_KEY_PREFIX}{session_id}")).await
}

async fn save_box<H: Host>(host: &H, gate: &Gate, record: &BoxRecord) -> Result<(), HostError> {
    let _hold = gate.hold().await;
    store::put(
        host,
        NAMESPACE,
        &format!("{BOX_KEY_PREFIX}{}", record.session_id),
        record,
    )
    .await
}

async fn register_target<H: Host>(
    host: &H,
    config: &PodmanRuntimeConfig,
) -> Result<(), HostError> {
    let detail = match config.host_id.as_deref() {
        Some(host_id) => format!("{} on {host_id}", config.image),
        None => format!("{} (auto host)", config.image),
    };
    let target = RuntimeTarget {
        id: RUNTIME_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Podman".to_owned(),
        icon: "box".to_owned(),
        description: "Isolated Podman container boxes on local or SSH compute hosts".to_owned(),
        priority: 80,
        readiness: RuntimeReadiness::Ready,
        status_detail: Some(detail),
        connect_action: Some("configure".to_owned()),
        connect_label: Some("Configure".to_owned()),
        disconnect_action: Some("disconnect".to_owned()),
        deploy_plan: None,
        inventory: None,
    };
    call_void(
        host,
        services::RUNTIMES,
        "register",
        &RegisterRuntimeReq { target },
    )
    .await
}

async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(
        topics::UI_UPDATED,
        json!({ "kind": "runtime", "id": RUNTIME_ID }),
    )
    .await
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
