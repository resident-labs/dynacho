use std::collections::BTreeSet;

use dyna_machines_contracts::{ListMachinesRes, METHOD_LIST, MachineRecord, MachineState};
use dyna_room::types::Principal;
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::cache::OutputCache;
use crate::exec::fetch_open_session;
use crate::manifest::{ID, MACHINES_SERVICE, OPS_SERVICE, SERVICE, TOOLS_SERVICE};
use crate::models::{ApprovedExecArgs, OpSubmitRes, SafeReceipt};
use crate::store;

pub(crate) const TOOL_NAME: &str = "hostexec";
const ACTIONS: [&str; 3] = ["list", "run", "read_output"];
const MAX_COMMAND_BYTES: usize = 16_384;

const DESCRIPTION: &str = "Run bounded shell commands on enrolled machines that are eligible for this room. Commands and cwd are persisted in room-visible op cards; never pass secrets in command or cwd; only raw output is requester-scoped. Actions: list (show active machines eligible for this room), run (submit a command on a machine by enrollment_id or slug; requires room eligibility and approval of kind machine.exec.<enrollment_id>; returns output inline on immediate approval or pending op_id when waiting), read_output (read cached stdout/stderr for a completed or failed op_id requested by this session; cached in memory for 15 minutes and cleared on host restart).";

#[derive(Debug, Deserialize)]
struct ToolArgs {
    action: String,
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    op_id: Option<String>,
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
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 60000, "description": "run: optional timeout in milliseconds (default 30000)" },
                "op_id": { "type": "string", "description": "read_output: operation id returned by run" }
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

pub(crate) async fn invoke(
    ctx: &Context,
    cache: &OutputCache,
    req: InvokeToolReq,
) -> InvokeToolRes {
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
        "run" => handle_run(ctx, cache, &req.session_id, &node.scope_id, args).await,
        "read_output" => handle_read_output(cache, &req.session_id, args.op_id),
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

async fn handle_run(
    ctx: &Context,
    cache: &OutputCache,
    session_id: &str,
    room_id: &str,
    args: ToolArgs,
) -> InvokeToolRes {
    let (machine_ref, command, cwd) = match validate_run_args(&args) {
        Ok(valid) => valid,
        Err(res) => return *res,
    };
    let record = match resolve_eligible_machine(ctx, room_id, &machine_ref).await {
        Ok(record) => record,
        Err(res) => return *res,
    };
    let submit_res = match submit_exec_op(
        ctx,
        SubmitSpec {
            session_id,
            room_id,
            record: &record,
            command: &command,
            cwd,
            timeout_ms: args.timeout_ms,
        },
    )
    .await
    {
        Ok(res) => res,
        Err(err) => return kernel_to_tool_err(err),
    };
    format_submit_outcome(cache, session_id, &record.enrollment_id, submit_res)
}

fn validate_run_args(
    args: &ToolArgs,
) -> Result<(String, String, Option<String>), Box<InvokeToolRes>> {
    let machine = args
        .machine
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Box::new(tool_err(
                "invalid_args",
                "run requires machine (enrollment_id or slug)",
            ))
        })?;
    let command = args
        .command
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Box::new(tool_err("invalid_args", "run requires non-empty command")))?;
    if command.len() > MAX_COMMAND_BYTES {
        return Err(Box::new(tool_err(
            "invalid_args",
            "command exceeds 16384 bytes",
        )));
    }
    if command.contains('\0') {
        return Err(Box::new(tool_err(
            "invalid_args",
            "command must not contain NUL bytes",
        )));
    }
    let cwd = match args.cwd.as_deref() {
        Some(dir) if !dir.starts_with('/') => {
            return Err(Box::new(tool_err(
                "invalid_args",
                "cwd must be an absolute path",
            )));
        }
        Some(dir) if dir.chars().any(char::is_control) => {
            return Err(Box::new(tool_err(
                "invalid_args",
                "cwd must not contain control characters",
            )));
        }
        Some(dir) => Some(dir.to_owned()),
        None => None,
    };
    Ok((machine.to_owned(), command.to_owned(), cwd))
}

async fn resolve_eligible_machine(
    ctx: &Context,
    room_id: &str,
    machine_ref: &str,
) -> Result<MachineRecord, Box<InvokeToolRes>> {
    let eligible: BTreeSet<String> = store::list_eligible(ctx, room_id)
        .await
        .map_err(|err| Box::new(kernel_to_tool_err(err)))?
        .into_iter()
        .collect();
    let listed: ListMachinesRes = ctx
        .call_service(MACHINES_SERVICE, METHOD_LIST, Payload::empty())
        .await
        .and_then(|p| p.parse_json())
        .map_err(|err| Box::new(kernel_to_tool_err(err)))?;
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
        0 => Err(Box::new(tool_err(
            "not_eligible",
            format!("machine '{machine_ref}' is not active and eligible for this room"),
        ))),
        1 => Ok(matches.remove(0)),
        _ => Err(Box::new(tool_err(
            "ambiguous_machine",
            format!("multiple eligible machines match slug '{machine_ref}'; specify enrollment_id"),
        ))),
    }
}

fn ensure_active_and_eligible(
    record: &MachineRecord,
    eligible: &BTreeSet<String>,
) -> Result<MachineRecord, Box<InvokeToolRes>> {
    if record.state != MachineState::Active {
        return Err(Box::new(tool_err(
            "machine_inactive",
            format!("machine '{}' is not active", record.enrollment_id),
        )));
    }
    if !eligible.contains(&record.enrollment_id) {
        return Err(Box::new(tool_err(
            "not_eligible",
            format!("machine '{}' is not eligible for this room", record.enrollment_id),
        )));
    }
    Ok(record.clone())
}

struct SubmitSpec<'a> {
    session_id: &'a str,
    room_id: &'a str,
    record: &'a MachineRecord,
    command: &'a str,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
}

async fn submit_exec_op(
    ctx: &Context,
    spec: SubmitSpec<'_>,
) -> Result<OpSubmitRes, KernelError> {
    let record = spec.record;
    let target = format!(
        "{}@{}:{}",
        record.exec_ssh.user, record.exec_ssh.destination, record.exec_ssh.port,
    );
    let args = ApprovedExecArgs {
        enrollment_id: record.enrollment_id.clone(),
        slug: record.slug.clone(),
        expected_peer: record.exec_ssh.expected_peer(),
        command: spec.command.to_owned(),
        cwd: spec.cwd.clone(),
        timeout_ms: spec.timeout_ms,
    };
    let mut details = serde_json::Map::new();
    details.insert("target".to_owned(), json!(target));
    if let Some(cwd) = spec.cwd.as_deref() {
        details.insert("cwd".to_owned(), json!(cwd));
    }
    details.insert("command".to_owned(), json!(spec.command));
    let card = json!({
        "title": format!("Run command on {}", record.slug),
        "body": "",
        "details": details,
    });
    let req = json!({
        "kind": format!("machine.exec.{}", record.enrollment_id),
        "room_id": spec.room_id,
        "actor": Principal::session(spec.session_id),
        "plugin_id": ID,
        "args": args,
        "summary": format!("hostexec {} ({})", record.slug, record.enrollment_id),
        "execute_service": SERVICE,
        "class": "delegated",
        "card": card,
    });
    ctx.call_service(OPS_SERVICE, "op_submit", Payload::json(&req)?)
        .await?
        .parse_json()
}

fn format_submit_outcome(
    cache: &OutputCache,
    session_id: &str,
    enrollment_id: &str,
    submit_res: OpSubmitRes,
) -> InvokeToolRes {
    let op = submit_res.operation;
    match op.state.as_str() {
        "done" => format_done_outcome(cache, session_id, op),
        "pending" => format_pending_outcome(&op.id, enrollment_id),
        _ => format_other_outcome(cache, session_id, op),
    }
}

fn format_done_outcome(
    cache: &OutputCache,
    session_id: &str,
    op: crate::models::OperationView,
) -> InvokeToolRes {
    let Some(receipt) = op
        .result
        .as_ref()
        .and_then(|r| serde_json::from_value::<SafeReceipt>(r.output.clone()).ok())
    else {
        return tool_err(
            "invalid_receipt",
            format!("operation {} finished without a valid execution receipt", op.id),
        );
    };
    let cached = cache
        .get(&op.id)
        .filter(|entry| entry.requester_session == session_id);
    let (stdout, stderr) = cached
        .as_ref()
        .map_or((String::new(), String::new()), |e| {
            (e.stdout.clone(), e.stderr.clone())
        });
    let body = json!({
        "op_id": op.id,
        "state": "done",
        "ok": receipt.ok,
        "status": receipt.status,
        "exit_code": receipt.exit_code,
        "truncated": receipt.truncated,
        "stdout": stdout,
        "stderr": stderr,
    });
    InvokeToolRes {
        ok: receipt.ok,
        summary: format!("hostexec done ({})", op.id),
        output: body.to_string(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: receipt.exit_code,
    }
}

fn format_pending_outcome(op_id: &str, enrollment_id: &str) -> InvokeToolRes {
    let output = json!({
        "op_id": op_id,
        "state": "pending",
        "message": format!("request {op_id} waits for approval on machine.exec.{enrollment_id}"),
    });
    InvokeToolRes {
        ok: false,
        summary: format!("approval pending ({op_id})"),
        output: output.to_string(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    }
}

fn is_pre_launch_refusal(state: &str, cause: &str) -> bool {
    state == "denied"
        || matches!(
            cause,
            "machine_busy"
                | "not_eligible"
                | "machine_inactive"
                | "machine_draining"
                | "machine_disabled"
                | "peer_mismatch"
                | "not_found"
                | "denied"
                | "forbidden"
                | "invalid_args"
                | "session_closed"
                | "invalid_session"
        )
}

fn format_other_outcome(
    cache: &OutputCache,
    session_id: &str,
    op: crate::models::OperationView,
) -> InvokeToolRes {
    let receipt = op
        .result
        .as_ref()
        .and_then(|r| serde_json::from_value::<SafeReceipt>(r.output.clone()).ok());
    let (summary, cause) = op
        .result
        .map_or((String::new(), String::new()), |r| (r.summary, r.cause));
    let cached = cache
        .get(&op.id)
        .filter(|entry| entry.requester_session == session_id);
    let (status_val, exit_code, truncated) = match (&receipt, &cached) {
        (Some(r), _) => (json!(r.status), r.exit_code, r.truncated),
        (None, Some(e)) => (json!(e.status), e.exit_code, e.truncated),
        (None, None) if is_pre_launch_refusal(&op.state, &cause) => (json!("refused"), None, false),
        (None, None) => (json!("unknown_interrupted"), None, false),
    };
    let mut output = json!({
        "op_id": op.id,
        "state": op.state,
        "ok": false,
        "status": status_val,
        "exit_code": exit_code,
        "truncated": truncated,
        "summary": summary,
        "cause": cause,
    });
    if let Some(entry) = cached {
        output["stdout"] = json!(entry.stdout);
        output["stderr"] = json!(entry.stderr);
    }
    InvokeToolRes {
        ok: false,
        summary: format!("hostexec {} ({})", op.state, op.id),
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

fn handle_read_output(
    cache: &OutputCache,
    session_id: &str,
    op_id: Option<String>,
) -> InvokeToolRes {
    let Some(op_id) = op_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return tool_err("invalid_args", "read_output requires op_id");
    };
    let Some(entry) = cache.get(&op_id) else {
        return tool_err(
            "output_unavailable",
            format!(
                "output for '{op_id}' is unavailable (it may have expired after 15 minutes or the host restarted)"
            ),
        );
    };
    if entry.requester_session != session_id {
        return tool_err(
            "forbidden",
            "only the requesting session may read this command output",
        );
    }
    tool_ok(
        format!("hostexec output ({op_id})"),
        json!({
            "op_id": entry.op_id,
            "status": entry.status,
            "exit_code": entry.exit_code,
            "truncated": entry.truncated,
            "stdout": entry.stdout,
            "stderr": entry.stderr,
        }),
        entry.exit_code,
    )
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
    match err {
        KernelError::Plugin { code, message } => tool_err(&code, message),
        other => tool_err("kernel_error", other.to_string()),
    }
}
