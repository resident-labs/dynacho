use std::time::Instant;

use dyna_machines_contracts::{
    ExecShellReq, ExecShellRes, ExecStatus, GetMachineReq, GetMachineRes, METHOD_EXEC_SHELL,
    METHOD_GET, MachineState,
};
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SessionTreeNode};
use nacho_kernel::{Context, KernelError, Payload};

use crate::cache::{CachedOutput, OutputCache};
use crate::manifest::{ID, MACHINES_SERVICE, SESSION_TREE_SERVICE};
use crate::models::{ApprovedExecArgs, ExecuteApprovedReq, SafeReceipt};
use crate::store;

pub(crate) async fn fetch_open_session(
    ctx: &Context,
    session_id: &str,
) -> Result<SessionTreeNode, KernelError> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Err(KernelError::plugin(
            "invalid_args",
            "calling session_id is required",
        ));
    }
    let node: SessionTreeNode = ctx
        .call_service(
            SESSION_TREE_SERVICE,
            METHOD_GET_NODE,
            Payload::json(&GetNodeReq {
                session_id: trimmed.to_owned(),
            })?,
        )
        .await?
        .parse_json()?;
    if !node.active {
        return Err(KernelError::plugin(
            "session_closed",
            "calling session is closed",
        ));
    }
    if node.scope_id.trim().is_empty() {
        return Err(KernelError::plugin(
            "invalid_session",
            "calling session has no room",
        ));
    }
    Ok(node)
}

pub(crate) async fn execute_approved(
    ctx: &Context,
    cache: &OutputCache,
    req: ExecuteApprovedReq,
) -> Result<SafeReceipt, KernelError> {
    if req.requested_by != ID {
        return Err(KernelError::plugin(
            "forbidden",
            format!("execute_approved requested_by '{}' is not '{ID}'", req.requested_by),
        ));
    }
    let args: ApprovedExecArgs = serde_json::from_value(req.args)
        .map_err(|err| KernelError::plugin("invalid_args", format!("invalid approved args: {err}")))?;
    let expected_kind = format!("machine.exec.{}", args.enrollment_id);
    if req.kind != expected_kind {
        return Err(KernelError::plugin(
            "unknown_kind",
            format!("unexpected approved op kind '{}'", req.kind),
        ));
    }
    let requester_session = req
        .actor
        .session_id()
        .map(str::to_owned)
        .ok_or_else(|| KernelError::plugin("forbidden", "approved op actor must be a session"))?;
    verify_dispatch_preconditions(ctx, &requester_session, &req.room_id, &args).await?;
    let exec_req = ExecShellReq {
        enrollment_id: args.enrollment_id,
        expected_peer: args.expected_peer,
        command: args.command,
        cwd: args.cwd,
        timeout_ms: args.timeout_ms,
        max_output_bytes: None,
    };
    let res: ExecShellRes = ctx
        .call_service(MACHINES_SERVICE, METHOD_EXEC_SHELL, Payload::json(&exec_req)?)
        .await?
        .parse_json()?;
    let receipt = map_exec_receipt(&res);
    cache.insert(CachedOutput {
        op_id: req.op_id,
        requester_session,
        status: res.status,
        exit_code: res.exit_code,
        truncated: res.truncated,
        stdout: res.stdout,
        stderr: res.stderr,
        inserted_at: Instant::now(),
    });
    receipt
}

fn map_exec_receipt(res: &ExecShellRes) -> Result<SafeReceipt, KernelError> {
    match res.status {
        ExecStatus::Done => Ok(SafeReceipt {
            ok: res.ok,
            exit_code: res.exit_code,
            truncated: res.truncated,
            status: res.status,
        }),
        ExecStatus::CwdUnavailable => Err(KernelError::plugin(
            "cwd_unavailable",
            "requested working directory is unavailable; command did not run",
        )),
        ExecStatus::Failed => {
            let code = res
                .exit_code
                .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
            Err(KernelError::plugin(
                "exec_failed",
                format!(
                    "command exited with status {code} (truncated: {}); call hostexec read_output with op_id",
                    res.truncated
                ),
            ))
        }
        ExecStatus::UnknownInterrupted => Err(KernelError::plugin(
            "unknown_interrupted",
            "command execution was interrupted; remote state is unknown (do not assume it did not run or stopped)",
        )),
    }
}

async fn verify_dispatch_preconditions(
    ctx: &Context,
    requester_session: &str,
    room_id: &str,
    args: &ApprovedExecArgs,
) -> Result<(), KernelError> {
    let node = fetch_open_session(ctx, requester_session).await?;
    if node.scope_id != room_id {
        return Err(KernelError::plugin(
            "forbidden",
            "requester session no longer belongs to op room",
        ));
    }
    if !store::is_eligible(ctx, room_id, &args.enrollment_id).await? {
        return Err(KernelError::plugin(
            "not_eligible",
            "machine is not eligible for this room",
        ));
    }
    let fetched: GetMachineRes = ctx
        .call_service(
            MACHINES_SERVICE,
            METHOD_GET,
            Payload::json(&GetMachineReq {
                enrollment_id: args.enrollment_id.clone(),
            })?,
        )
        .await?
        .parse_json()?;
    let Some(view) = fetched.machine else {
        return Err(KernelError::plugin(
            "not_found",
            "machine enrollment no longer exists",
        ));
    };
    if view.record.state != MachineState::Active {
        return Err(KernelError::plugin(
            "machine_inactive",
            "machine is not active",
        ));
    }
    if !view.record.exec_ssh.matches_peer(&args.expected_peer) {
        return Err(KernelError::plugin(
            "peer_mismatch",
            "machine SSH target changed since approval",
        ));
    }
    Ok(())
}
