use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manage::job_tool;
use crate::manifest::{FOREGROUND_MS, ID, JOB, MAX_RUNNING, RUN_COMMAND, SERVICE, TIMEOUT_CAP_MS};
use crate::poll::{cancel_timers, reconcile};
use crate::run::run_command;
use crate::state::JobsState;

const JOB_DESCRIPTION: &str = "Manage commands that moved to the background. status shows one job (id) or all of this session's jobs with their state, running time and the end of their output; output reads the next page of new output (up to 8 KiB of text); call it again if the reply says more output is available; cancel stops a job; if the room is waiting for it, you receive a cancellation result once it stops. It starts nothing: use run_command for that.";

fn run_description() -> String {
    format!(
        "Run a shell command in the session's sandbox and return its output. Provide a concise human-readable description. The command waits up to {} seconds, or until the owner or a session above you messages you. Then it keeps running as a job; when it ends, Dyna delivers its result to the session where delivery is possible. At most {MAX_RUNNING} active jobs per session. The job tool reads a job's new output, shows its status and cancels it. Do not detach a command yourself (nohup, setsid, a trailing &): the job mechanism does that. timeout_ms stops the command after that many milliseconds (up to {TIMEOUT_CAP_MS}); a background job stopped by its timeout also wakes you.",
        FOREGROUND_MS / 1000
    )
}

fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: RUN_COMMAND.to_owned(),
            description: run_description(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to execute" },
                    "description": { "type": "string", "description": "Short 3-7 word description of what this command does" },
                    "cwd": { "type": "string", "description": "Starting directory in a remote sandbox; omit to use its workspace" },
                    "timeout_ms": { "type": "integer", "description": "Optional timeout in milliseconds (up to 7200000)" }
                },
                "required": ["command", "description"]
            }),
        },
        ToolDef {
            name: JOB.to_owned(),
            description: JOB_DESCRIPTION.to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["status", "output", "cancel"] },
                    "id": { "type": "string", "description": "the job id, for output and cancel, and optionally for status" }
                },
                "required": ["action"]
            }),
        },
        crate::code::definition(),
    ]
}

async fn set_disabled_builtins(host: &dyn Host, names: &[&str]) {
    let _ = call_void(
        host,
        services::TOOLS,
        "set_disabled_builtins",
        &json!({ "names": names }),
    )
    .await;
}

pub(crate) async fn mounted(host: &dyn Host) {
    for def in tool_defs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def,
        };
        let _ = call_void(host, services::TOOLS, "register_tool", &req).await;
    }
    set_disabled_builtins(host, &[RUN_COMMAND, crate::code::CODE_EXEC]).await;
    let _ = reconcile(host).await;
}

pub(crate) async fn unmounted(host: &dyn Host) {
    host.subcall_sink().shutdown();
    host.boxed_runs().revoke_all();
    let _ = call_void(
        host,
        services::TOOLS,
        "unregister_plugin",
        &json!({ "plugin_id": ID }),
    )
    .await;
    set_disabled_builtins(host, &[]).await;
    cancel_timers(host).await;
}

pub(crate) async fn invoke_tool(
    state: &JobsState,
    host: &dyn Host,
    input: Value,
) -> Result<Value, HostError> {
    let req: InvokeToolReq = decode(input)?;
    let outcome = match req.tool_name.as_str() {
        RUN_COMMAND => run_command(state, host, &req.session_id, req.arguments).await,
        crate::code::CODE_EXEC => {
            crate::code::invoke(state, host, &req.session_id, req.arguments).await
        }
        JOB => job_tool(host, &req.session_id, req.arguments).await,
        other => {
            return Err(HostError::new(
                "unknown_tool",
                format!("unknown tool '{other}'"),
            ));
        }
    };
    let res = outcome.unwrap_or_else(|error| InvokeToolRes {
        ok: false,
        summary: format!("error [{}]", error.code),
        output: error.message,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    });
    encode(&res)
}
