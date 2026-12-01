use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manage::job_tool;
use crate::manifest::{
    COMPUTE_HOSTS_SERVICE, HOST_DEFAULT_TIMEOUT_MS, ID, LINK_SERVICE, OPS_SERVICE, SERVICE,
    TIMEOUT_CAP_MS,
};
use crate::run::{RunArgs, check_capacity, result, wait_foreground};
use crate::shell::{self, RemoteStart};
use crate::state::JobsState;
use crate::store::{Job, JobState, insert_job};

#[derive(Deserialize)]
struct HostEntry {
    id: String,
}

#[derive(Deserialize)]
struct ListHostsRes {
    #[serde(default)]
    hosts: Vec<HostEntry>,
}

#[derive(Deserialize)]
struct SubmittedResult {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    output: Value,
}

#[derive(Deserialize)]
struct SubmittedOp {
    id: String,
    state: String,
    #[serde(default)]
    result: Option<SubmittedResult>,
}

#[derive(Deserialize)]
struct OpSubmitOut {
    operation: SubmittedOp,
}

#[derive(Deserialize)]
struct HostExecArgs {
    session_id: String,
    host: String,
    command: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    timeout_ms: Option<i64>,
}

#[derive(Deserialize)]
struct ExecuteApprovedReq {
    args: HostExecArgs,
}

#[derive(Deserialize)]
struct LinkEnvelope {
    session_id: String,
    #[serde(default)]
    payload: Value,
}

pub(crate) async fn register_allowlist(host: &dyn Host) {
    let req = json!({
        "plugin_id": ID,
        "service": SERVICE,
        "methods": ["link_host_job", "link_host_manage"],
    });
    let _ = call_void(host, LINK_SERVICE, "allow", &req).await;
}

async fn ensure_host_exists(host: &dyn Host, host_id: &str) -> Result<(), HostError> {
    let listed: ListHostsRes = call_json(host, COMPUTE_HOSTS_SERVICE, "list", &json!({})).await?;
    let mut ids: Vec<String> = listed.hosts.into_iter().map(|entry| entry.id).collect();
    ids.sort();
    if ids.iter().any(|id| id == host_id) {
        return Ok(());
    }
    let message = if ids.is_empty() {
        format!("unknown host '{host_id}'; no compute hosts are registered")
    } else {
        format!(
            "unknown host '{host_id}'; registered hosts: {}",
            ids.join(", ")
        )
    };
    Err(HostError::new("unknown_host", message))
}

fn card_body(host_id: &str) -> String {
    let mut body = format!("Run any command on {host_id} until the session closes.");
    if host_id == "local" {
        body.push_str("\nWarning: this host runs dynacho-host and holds the model sign-ins.");
    }
    body
}

fn build_op_req(session_id: &str, room_id: &str, host_id: &str, args: RunArgs) -> Value {
    let description = args.description.unwrap_or_default();
    json!({
        "kind": format!("host.exec.{host_id}"),
        "class": "delegated",
        "room_id": room_id,
        "actor_session": session_id,
        "plugin_id": ID,
        "execute_service": SERVICE,
        "card": {
            "title": format!("asks to run commands on {host_id}"),
            "body": card_body(host_id),
            "details": {
                "host": host_id,
                "command": args.command,
                "description": description,
                "grant_option": true,
            },
        },
        "args": {
            "session_id": session_id,
            "host": host_id,
            "command": args.command,
            "description": description,
            "timeout_ms": args.timeout_ms,
        },
    })
}

pub(crate) async fn submit_host_command(
    host: &dyn Host,
    session_id: &str,
    host_id: String,
    args: RunArgs,
) -> Result<InvokeToolRes, HostError> {
    ensure_host_exists(host, &host_id).await?;
    let node: SessionTreeNode = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    let req = build_op_req(session_id, &node.scope_id, &host_id, args);
    let submitted: OpSubmitOut = call_json(host, OPS_SERVICE, "op_submit", &req).await?;
    let op = submitted.operation;
    match op.state.as_str() {
        "done" => decode(op.result.map_or(Value::Null, |res| res.output)),
        "pending" => Ok(result(
            false,
            "approval pending".to_owned(),
            format!(
                "Permission required to run on '{host_id}' (operation {}); waiting for approval.",
                op.id
            ),
            None,
        )),
        "failed" => {
            let summary = op
                .result
                .map(|res| res.summary)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "host command failed".to_owned());
            Err(HostError::new("approval_failed", summary))
        }
        other => Err(HostError::new(
            "approval_failed",
            format!("unexpected operation state '{other}'"),
        )),
    }
}

async fn use_systemd_for(state: &JobsState, host: &dyn Host, host_id: &str) -> bool {
    if let Some(cached) = state.cached_systemd(host_id) {
        return cached;
    }
    let ok = shell::probe_systemd_user(host, host_id).await;
    state.set_systemd(host_id, ok);
    ok
}

pub(crate) async fn execute_approved(
    state: &JobsState,
    host: &dyn Host,
    input: Value,
) -> Result<Value, HostError> {
    let req: ExecuteApprovedReq = decode(input)?;
    let args = req.args;
    check_capacity(host, &args.session_id).await?;
    let use_systemd = use_systemd_for(state, host, &args.host).await;
    let timeout_ms = args
        .timeout_ms
        .unwrap_or(HOST_DEFAULT_TIMEOUT_MS)
        .clamp(1, TIMEOUT_CAP_MS);
    let timeout_secs = u64::try_from((timeout_ms + 999) / 1000).unwrap_or(1).max(1);
    let id = state.next_id(host.now_ms());
    let started = shell::start_remote(
        host,
        RemoteStart {
            host_id: &args.host,
            id: &id,
            script: &args.command,
            timeout_secs,
            use_systemd,
        },
    )
    .await?;
    let job = Job {
        id,
        session_id: args.session_id,
        command: args.command,
        description: args.description,
        started_ms: host.now_ms(),
        state: JobState::Running,
        exit_code: None,
        pgid: started.pgid,
        dir: started.dir,
        background: false,
        woken: false,
        timeout_ms: Some(timeout_ms),
        cause: None,
        ended_ms: None,
        read_offset: 0,
        polls: 0,
        host: Some(args.host),
    };
    insert_job(host, &job).await?;
    let res = wait_foreground(host, &job).await?;
    encode(&res)
}

pub(crate) async fn link_host_job(host: &dyn Host, input: Value) -> Result<Value, HostError> {
    let env: LinkEnvelope = decode(input)?;
    let args: RunArgs = decode(env.payload)?;
    if args.command.trim().is_empty() {
        return Err(HostError::new("invalid", "command must not be empty"));
    }
    let host_id = args
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| HostError::new("invalid", "host is required"))?
        .to_owned();
    let res = submit_host_command(host, &env.session_id, host_id, args).await?;
    encode(&res)
}

pub(crate) async fn link_host_manage(host: &dyn Host, input: Value) -> Result<Value, HostError> {
    let env: LinkEnvelope = decode(input)?;
    let res = job_tool(host, &env.session_id, env.payload).await?;
    encode(&res)
}
