use nacho_contracts::compute_hosts::{HostExecReq, HostExecRes};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::forward::{self, ForwardSpec};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{
    ASSIGN_PREFIX, CONFIG_KEY, CONTAINER_SHARED_PATH, HOST_PREFIX, LOCAL_HOST_ID, NAMESPACE,
    SERVICE, SHARE_DOWN_EXIT, SHARE_UNMOUNTABLE_EXIT, SSH_PROVIDER_SERVICE,
};
use crate::scripts::{
    MOUNT_FOLDER_SCRIPT, PODMAN_SEES_SCRIPT, REMOTE_HEALTH_SCRIPT, local_mkdir_command,
    server_active_command, share_script, share_server_command,
};
use crate::store;
use crate::types::{
    AssignReq, AssignRes, HeartbeatHostReq, HeartbeatHostRes, HostMountStatus, PathForReq,
    PathForRes, PodmanMountState, SharedFsConfig, StatusRes,
};

const LOCAL_TIMEOUT_MS: u64 = 15_000;
const REMOTE_TIMEOUT_MS: u64 = 30_000;
const ASSIGN_CALLERS: &[&str] = &["dyna.rooms"];
const CONFIGURE_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.rooms"];
const UI_CALLER_PREFIX: &str = "nacho.ui-";

#[derive(Debug, Deserialize)]
struct TargetRes {
    #[serde(default)]
    ssh_target: Option<String>,
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    caller: Option<&str>,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "configure" => {
            require_configure_caller(caller)?;
            configure(host, decode(input)?).await
        }
        "assign" => {
            require_assign_caller(caller)?;
            assign(host, decode(input)?).await
        }
        "path_for" => path_for(host, decode(input)?).await,
        "heartbeat_host" => heartbeat_host(host, decode(input)?).await,
        "status" => status(host).await,
        _ => Err(unknown(SERVICE, method)),
    }
}

fn require_assign_caller(caller: Option<&str>) -> Result<(), HostError> {
    match caller {
        Some(id) if ASSIGN_CALLERS.contains(&id) => Ok(()),
        _ => Err(unauthorized("assign", caller)),
    }
}

fn require_configure_caller(caller: Option<&str>) -> Result<(), HostError> {
    match caller {
        Some(id) if CONFIGURE_CALLERS.contains(&id) || id.starts_with(UI_CALLER_PREFIX) => Ok(()),
        _ => Err(unauthorized("configure", caller)),
    }
}

fn unauthorized(method: &str, caller: Option<&str>) -> HostError {
    let who = caller.unwrap_or("untrusted");
    HostError::new(
        "unauthorized",
        format!("caller {who:?} is not allowed to call {SERVICE}.{method}"),
    )
}

async fn configure<H: Host>(host: &H, cfg: SharedFsConfig) -> Result<Value, HostError> {
    validate_config(&cfg)?;
    store::put_cas(host, NAMESPACE, CONFIG_KEY, &cfg).await?;
    encode(&cfg)
}

pub(crate) fn validate_config(cfg: &SharedFsConfig) -> Result<(), HostError> {
    validate_non_empty("local_binary", &cfg.local_binary)?;
    validate_non_empty("remote_binary", &cfg.remote_binary)?;
    validate_non_empty("server_root", &cfg.server_root)?;
    validate_socket_path("server_socket", &cfg.server_socket)?;
    validate_non_empty("remote_mount_dir", &cfg.remote_mount_dir)?;
    validate_non_empty("remote_cache_dir", &cfg.remote_cache_dir)?;
    validate_socket_path("remote_socket", &cfg.remote_socket)?;
    Ok(())
}

fn validate_socket_path(field: &str, value: &str) -> Result<(), HostError> {
    validate_non_empty(field, value)?;
    if value.contains(':') {
        return Err(HostError::new(
            "invalid_argument",
            format!("{field} must not contain ':'"),
        ));
    }
    Ok(())
}

async fn assign<H: Host>(host: &H, req: AssignReq) -> Result<Value, HostError> {
    validate_non_empty("session_id", &req.session_id)?;
    validate_folder_id(&req.folder_id)?;
    let key = format!("{ASSIGN_PREFIX}{}", req.session_id);
    store::put_cas(host, NAMESPACE, &key, &req.folder_id).await?;
    encode(&AssignRes {
        session_id: req.session_id,
        folder_id: req.folder_id,
    })
}

async fn path_for<H: Host>(host: &H, req: PathForReq) -> Result<Value, HostError> {
    validate_non_empty("session_id", &req.session_id)?;
    validate_non_empty("host_id", &req.host_id)?;
    let cfg = load_config(host).await?;
    let folder_id = resolve_folder_id(host, &req.session_id).await?;
    ensure_share_server(host, &cfg).await?;

    let host_path = if req.host_id == LOCAL_HOST_ID {
        ensure_local_folder(host, &cfg, &folder_id).await?
    } else {
        ensure_remote_path(host, &cfg, &req.host_id, &folder_id).await?
    };

    let webdav_url = cfg
        .webdav_base_url
        .as_deref()
        .map(|base| format!("{}/{}/shared", base.trim_end_matches('/'), folder_id));

    encode(&PathForRes {
        host_path,
        container_path: CONTAINER_SHARED_PATH.to_owned(),
        webdav_url,
    })
}

async fn heartbeat_host<H: Host>(host: &H, req: HeartbeatHostReq) -> Result<Value, HostError> {
    validate_non_empty("host_id", &req.host_id)?;
    let cfg = load_config(host).await?;
    let res = if req.host_id == LOCAL_HOST_ID {
        heartbeat_local(host, &cfg).await?
    } else {
        heartbeat_remote(host, &cfg, &req.host_id).await?
    };
    encode(&res)
}

async fn status<H: Host>(host: &H) -> Result<Value, HostError> {
    let cfg = load_config(host).await?;
    let server_active = is_server_active(host).await?;
    let hosts: Vec<HostMountStatus> = store::list_prefix(host, NAMESPACE, HOST_PREFIX).await?;
    encode(&StatusRes {
        server_active,
        server_socket: cfg.server_socket,
        hosts,
    })
}

async fn ensure_local_folder<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
    folder_id: &str,
) -> Result<String, HostError> {
    let host_path = join_shared_path(&cfg.server_root, folder_id);
    let res = run_local(host, local_mkdir_command(&host_path)).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "mkdir_failed",
            format!("failed to create local shared folder: {}", err_text(&res.stdout, &res.stderr)),
        ));
    }
    let state = HostMountStatus {
        host_id: LOCAL_HOST_ID.to_owned(),
        forward_active: true,
        mount_active: true,
        podman_state: PodmanMountState::NotApplicable,
        last_error: None,
    };
    save_host_status(host, &state).await?;
    Ok(host_path)
}

async fn ensure_remote_path<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
    host_id: &str,
    folder_id: &str,
) -> Result<String, HostError> {
    let ssh_target = resolve_ssh_target(host, host_id).await?;
    let spec = ForwardSpec {
        host_id,
        ssh_target: &ssh_target,
        local_socket: &cfg.server_socket,
        remote_socket: &cfg.remote_socket,
    };
    if let Err(err) = forward::ensure(host, &spec).await {
        record_host_failure(host, host_id, false, &err.message).await;
        return Err(err);
    }
    if let Err(err) = ensure_remote_mount(host, cfg, host_id).await {
        record_host_failure(host, host_id, true, &err.message).await;
        return Err(err);
    }
    let host_path = join_shared_path(&cfg.remote_mount_dir, folder_id);
    if let Err(err) = ensure_remote_folder(host, cfg, host_id, &host_path).await {
        record_host_failure(host, host_id, true, &err.message).await;
        return Err(err);
    }
    let state = HostMountStatus {
        host_id: host_id.to_owned(),
        forward_active: true,
        mount_active: true,
        podman_state: PodmanMountState::Verified,
        last_error: None,
    };
    save_host_status(host, &state).await?;
    Ok(host_path)
}

async fn heartbeat_local<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
) -> Result<HeartbeatHostRes, HostError> {
    if is_server_active(host).await? {
        return Ok(HeartbeatHostRes {
            host_id: LOCAL_HOST_ID.to_owned(),
            healthy: true,
            repaired: false,
            detail: None,
        });
    }
    ensure_share_server(host, cfg).await?;
    Ok(HeartbeatHostRes {
        host_id: LOCAL_HOST_ID.to_owned(),
        healthy: true,
        repaired: true,
        detail: Some("restarted share server".to_owned()),
    })
}

async fn heartbeat_remote<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
    host_id: &str,
) -> Result<HeartbeatHostRes, HostError> {
    let forward_ok = forward::is_active(host, host_id).await?;
    let probe = probe_remote_health(host, cfg, host_id).await?;
    if forward_ok && probe.is_ok() {
        let state = HostMountStatus {
            host_id: host_id.to_owned(),
            forward_active: true,
            mount_active: true,
            podman_state: PodmanMountState::Verified,
            last_error: None,
        };
        save_host_status(host, &state).await?;
        return Ok(HeartbeatHostRes {
            host_id: host_id.to_owned(),
            healthy: true,
            repaired: false,
            detail: None,
        });
    }
    repair_remote(host, cfg, host_id).await
}

async fn repair_remote<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
    host_id: &str,
) -> Result<HeartbeatHostRes, HostError> {
    ensure_share_server(host, cfg).await?;
    let ssh_target = resolve_ssh_target(host, host_id).await?;
    let spec = ForwardSpec {
        host_id,
        ssh_target: &ssh_target,
        local_socket: &cfg.server_socket,
        remote_socket: &cfg.remote_socket,
    };
    if let Err(err) = forward::ensure(host, &spec).await {
        record_host_failure(host, host_id, false, &err.message).await;
        return Ok(unhealthy_heartbeat(host_id, err.message));
    }
    if let Err(err) = ensure_remote_mount(host, cfg, host_id).await {
        record_host_failure(host, host_id, true, &err.message).await;
        return Ok(unhealthy_heartbeat(host_id, err.message));
    }
    let state = HostMountStatus {
        host_id: host_id.to_owned(),
        forward_active: true,
        mount_active: true,
        podman_state: PodmanMountState::Verified,
        last_error: None,
    };
    save_host_status(host, &state).await?;
    Ok(HeartbeatHostRes {
        host_id: host_id.to_owned(),
        healthy: true,
        repaired: true,
        detail: Some("repaired forward and mount".to_owned()),
    })
}

fn unhealthy_heartbeat(host_id: &str, detail: String) -> HeartbeatHostRes {
    HeartbeatHostRes {
        host_id: host_id.to_owned(),
        healthy: false,
        repaired: false,
        detail: Some(detail),
    }
}

async fn probe_remote_health<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
    host_id: &str,
) -> Result<Result<(), String>, HostError> {
    let basic = run_remote(
        host,
        host_id,
        vec![
            "bash".to_owned(),
            "-c".to_owned(),
            REMOTE_HEALTH_SCRIPT.to_owned(),
            "dynacho-sharefs-check".to_owned(),
            cfg.remote_socket.clone(),
            cfg.remote_mount_dir.clone(),
        ],
    )
    .await?;
    if basic.exit_code != 0 {
        return Ok(Err(err_text(&basic.stdout, &basic.stderr)));
    }
    let podman = run_remote(
        host,
        host_id,
        vec![
            "bash".to_owned(),
            "-c".to_owned(),
            PODMAN_SEES_SCRIPT.to_owned(),
            "dynacho-sharefs-podman".to_owned(),
            cfg.remote_mount_dir.clone(),
            cfg.remote_cache_dir.clone(),
        ],
    )
    .await?;
    if podman.exit_code != 0 {
        return Ok(Err(err_text(&podman.stdout, &podman.stderr)));
    }
    Ok(Ok(()))
}

async fn ensure_remote_mount<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
    host_id: &str,
) -> Result<(), HostError> {
    let res = run_remote(
        host,
        host_id,
        vec![
            "bash".to_owned(),
            "-c".to_owned(),
            share_script(),
            "dynacho-sharefs".to_owned(),
            cfg.remote_mount_dir.clone(),
            cfg.remote_cache_dir.clone(),
            cfg.remote_binary.clone(),
            cfg.remote_socket.clone(),
        ],
    )
    .await?;
    if res.exit_code == 0 {
        return Ok(());
    }
    let code = if res.exit_code == SHARE_UNMOUNTABLE_EXIT {
        "share_unmountable"
    } else {
        "share_down"
    };
    Err(HostError::new(code, err_text(&res.stdout, &res.stderr)))
}

async fn ensure_remote_folder<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
    host_id: &str,
    host_path: &str,
) -> Result<(), HostError> {
    let res = run_remote(
        host,
        host_id,
        vec![
            "bash".to_owned(),
            "-c".to_owned(),
            MOUNT_FOLDER_SCRIPT.to_owned(),
            "dynacho-sharefs".to_owned(),
            host_path.to_owned(),
            cfg.remote_mount_dir.clone(),
        ],
    )
    .await?;
    if res.exit_code == 0 {
        return Ok(());
    }
    if res.exit_code == SHARE_DOWN_EXIT {
        return Err(HostError::new("share_down", "the mount is down"));
    }
    Err(HostError::new(
        "mkdir_failed",
        err_text(&res.stdout, &res.stderr),
    ))
}

async fn ensure_share_server<H: Host>(
    host: &H,
    cfg: &SharedFsConfig,
) -> Result<(), HostError> {
    let cmd = share_server_command(&cfg.local_binary, &cfg.server_root, &cfg.server_socket);
    let res = run_local(host, cmd).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "share_server_failed",
            format!(
                "failed to ensure share server: {}",
                err_text(&res.stdout, &res.stderr)
            ),
        ));
    }
    Ok(())
}

async fn is_server_active<H: Host>(host: &H) -> Result<bool, HostError> {
    let res = run_local(host, server_active_command()).await?;
    Ok(res.exit_code == 0)
}

async fn resolve_ssh_target<H: Host>(host: &H, host_id: &str) -> Result<String, HostError> {
    let res: TargetRes = call_json(
        host,
        SSH_PROVIDER_SERVICE,
        "get_target",
        &json!({ "host_id": host_id }),
    )
    .await?;
    res.ssh_target.ok_or_else(|| {
        HostError::new(
            "ssh_target_missing",
            format!("no SSH target configured for compute host {host_id}"),
        )
    })
}

async fn resolve_folder_id<H: Host>(host: &H, session_id: &str) -> Result<String, HostError> {
    let key = format!("{ASSIGN_PREFIX}{session_id}");
    if let Some(folder_id) = store::get::<H, String>(host, NAMESPACE, &key).await? {
        validate_folder_id(&folder_id)?;
        return Ok(folder_id);
    }
    validate_folder_id(session_id)?;
    Ok(session_id.to_owned())
}

async fn load_config<H: Host>(host: &H) -> Result<SharedFsConfig, HostError> {
    Ok(store::get(host, NAMESPACE, CONFIG_KEY)
        .await?
        .unwrap_or_default())
}

async fn save_host_status<H: Host>(host: &H, state: &HostMountStatus) -> Result<(), HostError> {
    let key = format!("{HOST_PREFIX}{}", state.host_id);
    store::put_cas(host, NAMESPACE, &key, state).await
}

async fn record_host_failure<H: Host>(
    host: &H,
    host_id: &str,
    forward_active: bool,
    message: &str,
) {
    let state = HostMountStatus {
        host_id: host_id.to_owned(),
        forward_active,
        mount_active: false,
        podman_state: PodmanMountState::Unverified,
        last_error: Some(message.to_owned()),
    };
    let _ = save_host_status(host, &state).await;
}

async fn run_local<H: Host>(host: &H, command: String) -> Result<ShellRunRes, HostError> {
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: Some(LOCAL_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    call_json(host, services::SHELL_LOCAL, "run", &req).await
}

async fn run_remote<H: Host>(
    host: &H,
    host_id: &str,
    argv: Vec<String>,
) -> Result<HostExecRes, HostError> {
    let req = HostExecReq {
        host_id: host_id.to_owned(),
        argv,
        stdin: None,
        timeout_ms: Some(REMOTE_TIMEOUT_MS),
        stream_session_id: None,
    };
    call_json(host, services::COMPUTE_HOSTS, "exec", &req).await
}

fn join_shared_path(root: &str, folder_id: &str) -> String {
    format!("{}/{}/shared", root.trim_end_matches('/'), folder_id)
}

fn validate_non_empty(field: &str, value: &str) -> Result<(), HostError> {
    if value.trim().is_empty() {
        return Err(HostError::new(
            "invalid_argument",
            format!("{field} must not be empty"),
        ));
    }
    Ok(())
}

fn validate_folder_id(folder_id: &str) -> Result<(), HostError> {
    if folder_id.is_empty()
        || folder_id == "."
        || folder_id == ".."
        || folder_id.contains('/')
        || folder_id.contains('\\')
        || folder_id.contains('\0')
        || folder_id.chars().any(char::is_whitespace)
    {
        return Err(HostError::new(
            "invalid_folder_id",
            format!("invalid folder_id {folder_id:?}"),
        ));
    }
    Ok(())
}

fn err_text(stdout: &str, stderr: &str) -> String {
    let err = stderr.trim();
    if !err.is_empty() {
        return err.to_owned();
    }
    let out = stdout.trim();
    if !out.is_empty() {
        return out.to_owned();
    }
    "command failed".to_owned()
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
