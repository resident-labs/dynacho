use std::collections::BTreeSet;

use dyna_machines_contracts::{
    ExecShellReq, ExecShellRes, ExecStatus, ListMachinesRes, METHOD_EXEC_SHELL, METHOD_LIST,
    MachineRecord, MachineState,
};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::exec::fetch_open_session;
use crate::manifest::{ID, MACHINES_SERVICE, SERVICE, TOOLS_SERVICE};
use crate::store;

pub(crate) const TOOL_NAME: &str = "hostexec";
const ACTIONS: [&str; 2] = ["list", "run"];
const MAX_COMMAND_BYTES: usize = 16_384;

const DESCRIPTION: &str = "Run bounded shell commands on enrolled machines that are eligible for this room. Never pass secrets in command or cwd. Actions: list (show active machines eligible for this room), run (execute a command on a machine by enrollment_id or slug; returns status, exit_code, stdout, and stderr directly).";

#[derive(Debug, Deserialize)]
pub(crate) struct ToolArgs {
    pub action: String,
    #[serde(default)]
    pub machine: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

pub(crate) fn tool_def() -> ToolDef {
    ToolDef {
        name: TOOL_NAME.to_owned(),
        description: DESCRIPTION.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ACTIONS },
                "machine": { "type": "string", "description": "run: machine enrollment_id or slug" },
                "command": { "type": "string", "description": "run: shell command to execute" },
                "cwd": { "type": "string", "description": "run: optional remote working directory" },
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 60000, "description": "run: optional timeout in milliseconds (default 30000)" }
            },
            "required": ["action"]
        }),
    }
}

pub(crate) async fn register(ctx: &Context) {
    let req = RegisterToolReq {
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        def: tool_def(),
    };
    if let Ok(payload) = Payload::json(&req) {
        let _ = ctx.call_service(TOOLS_SERVICE, "register_tool", payload).await;
    }
}

pub(crate) async fn unregister(ctx: &Context) {
    if let Ok(payload) = Payload::json(&json!({ "plugin_id": ID })) {
        let _ = ctx
            .call_service(TOOLS_SERVICE, "unregister_plugin", payload)
            .await;
    }
}

pub(crate) async fn invoke(ctx: &Context, req: InvokeToolReq) -> InvokeToolRes {
    if req.tool_name != TOOL_NAME {
        return tool_err("unknown_tool", format!("unsupported tool '{}'", req.tool_name));
    }
    let node = match fetch_open_session(ctx, &req.session_id).await {
        Ok(node) => node,
        Err(err) => return kernel_to_tool_err(err),
    };
    let args: ToolArgs = match serde_json::from_value(req.arguments) {
        Ok(args) => args,
        Err(err) => return tool_err("invalid_args", format!("invalid arguments: {err}")),
    };
    match args.action.as_str() {
        "list" => handle_list(ctx, &node.scope_id).await,
        "run" => handle_run(ctx, &node.scope_id, args).await,
        other => tool_err(
            "unknown_action",
            format!("unknown action '{other}'; use one of {}", ACTIONS.join(", ")),
        ),
    }
}

async fn handle_list(ctx: &Context, room_id: &str) -> InvokeToolRes {
    let eligible: BTreeSet<String> = match store::list_eligible(ctx, room_id).await {
        Ok(ids) => ids.into_iter().collect(),
        Err(err) => return kernel_to_tool_err(err),
    };
    let listed: ListMachinesRes = match ctx
        .call_service(MACHINES_SERVICE, METHOD_LIST, Payload::empty())
        .await
        .and_then(|p| p.parse_json())
    {
        Ok(res) => res,
        Err(err) => return kernel_to_tool_err(err),
    };
    let machines: Vec<Value> = listed
        .machines
        .into_iter()
        .filter(|view| {
            view.record.state == MachineState::Active
                && eligible.contains(&view.record.enrollment_id)
        })
        .map(|view| {
            let rec = view.record;
            json!({
                "enrollment_id": rec.enrollment_id,
                "slug": rec.slug,
                "label": rec.label,
                "user": rec.exec_ssh.user,
                "destination": rec.exec_ssh.destination,
                "port": rec.exec_ssh.port,
            })
        })
        .collect();
    tool_ok(
        format!("hostexec list ({} eligible)", machines.len()),
        json!({ "machines": machines }),
        None,
    )
}

async fn handle_run(ctx: &Context, room_id: &str, args: ToolArgs) -> InvokeToolRes {
    let (machine_ref, command, cwd) = match validate_run_args(&args) {
        Ok(valid) => valid,
        Err((code, message)) => return tool_err(&code, message),
    };
    let record = match resolve_eligible_machine(ctx, room_id, &machine_ref).await {
        Ok(record) => record,
        Err((code, message)) => return tool_err(&code, message),
    };
    let exec_req = ExecShellReq {
        enrollment_id: record.enrollment_id,
        expected_peer: record.exec_ssh.expected_peer(),
        command,
        cwd,
        timeout_ms: args.timeout_ms,
        max_output_bytes: None,
    };
    let payload = match Payload::json(&exec_req) {
        Ok(payload) => payload,
        Err(err) => return kernel_to_tool_err(err),
    };
    let res: ExecShellRes = match ctx
        .call_service(MACHINES_SERVICE, METHOD_EXEC_SHELL, payload)
        .await
        .and_then(|p| p.parse_json())
    {
        Ok(res) => res,
        Err(err) => return kernel_to_tool_err(err),
    };
    let body = json!({
        "ok": res.ok,
        "status": res.status,
        "exit_code": res.exit_code,
        "truncated": res.truncated,
        "stdout": res.stdout,
        "stderr": res.stderr,
    });
    InvokeToolRes {
        ok: res.ok,
        summary: format!("hostexec {} ({})", record.slug, exec_status_label(res.status)),
        output: body.to_string(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: res.exit_code,
    }
}

fn exec_status_label(status: ExecStatus) -> &'static str {
    match status {
        ExecStatus::Done => "done",
        ExecStatus::Failed => "failed",
        ExecStatus::UnknownInterrupted => "unknown_interrupted",
    }
}

pub(crate) fn validate_run_args(
    args: &ToolArgs,
) -> Result<(String, String, Option<String>), (String, String)> {
    let machine = args
        .machine
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                "invalid_args".to_owned(),
                "run requires machine (enrollment_id or slug)".to_owned(),
            )
        })?;
    let command = args
        .command
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            (
                "invalid_args".to_owned(),
                "run requires non-empty command".to_owned(),
            )
        })?;
    if command.len() > MAX_COMMAND_BYTES {
        return Err((
            "invalid_args".to_owned(),
            "command exceeds 16384 bytes".to_owned(),
        ));
    }
    if command.contains('\0') {
        return Err((
            "invalid_args".to_owned(),
            "command must not contain NUL bytes".to_owned(),
        ));
    }
    let cwd = match args.cwd.as_deref() {
        Some(dir) if !dir.starts_with('/') => {
            return Err((
                "invalid_args".to_owned(),
                "cwd must be an absolute path".to_owned(),
            ));
        }
        Some(dir) if dir.chars().any(char::is_control) => {
            return Err((
                "invalid_args".to_owned(),
                "cwd must not contain control characters".to_owned(),
            ));
        }
        Some(dir) => Some(dir.to_owned()),
        None => None,
    };
    Ok((machine.to_owned(), command.to_owned(), cwd))
}

pub(crate) async fn resolve_eligible_machine(
    ctx: &Context,
    room_id: &str,
    machine_ref: &str,
) -> Result<MachineRecord, (String, String)> {
    let eligible: BTreeSet<String> = store::list_eligible(ctx, room_id)
        .await
        .map_err(kernel_err_pair)?
        .into_iter()
        .collect();
    let listed: ListMachinesRes = ctx
        .call_service(MACHINES_SERVICE, METHOD_LIST, Payload::empty())
        .await
        .and_then(|p| p.parse_json())
        .map_err(kernel_err_pair)?;
    if let Some(view) = listed
        .machines
        .iter()
        .find(|v| v.record.enrollment_id == machine_ref)
    {
        return ensure_active_and_eligible(&view.record, &eligible);
    }
    let mut matches: Vec<MachineRecord> = listed
        .machines
        .into_iter()
        .filter(|v| {
            v.record.slug == machine_ref
                && v.record.state == MachineState::Active
                && eligible.contains(&v.record.enrollment_id)
        })
        .map(|v| v.record)
        .collect();
    match matches.len() {
        0 => Err((
            "not_eligible".to_owned(),
            format!("machine '{machine_ref}' is not active and eligible for this room"),
        )),
        1 => Ok(matches.remove(0)),
        _ => Err((
            "ambiguous_machine".to_owned(),
            format!("multiple eligible machines match slug '{machine_ref}'; specify enrollment_id"),
        )),
    }
}

fn ensure_active_and_eligible(
    record: &MachineRecord,
    eligible: &BTreeSet<String>,
) -> Result<MachineRecord, (String, String)> {
    if record.state != MachineState::Active {
        return Err((
            "machine_inactive".to_owned(),
            format!("machine '{}' is not active", record.enrollment_id),
        ));
    }
    if !eligible.contains(&record.enrollment_id) {
        return Err((
            "not_eligible".to_owned(),
            format!("machine '{}' is not eligible for this room", record.enrollment_id),
        ));
    }
    Ok(record.clone())
}

fn kernel_err_pair(err: KernelError) -> (String, String) {
    match err {
        KernelError::Plugin { code, message } => (code, message),
        other => ("kernel_error".to_owned(), other.to_string()),
    }
}

fn tool_ok(summary: String, output: Value, exit_code: Option<i32>) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary,
        output: output.to_string(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code,
    }
}

fn tool_err(code: &str, message: impl Into<String>) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: format!("error [{code}]"),
        output: message.into(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    }
}

fn kernel_to_tool_err(err: KernelError) -> InvokeToolRes {
    let (code, message) = kernel_err_pair(err);
    tool_err(&code, message)
}
