use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manage::job_tool;
use crate::manifest::{ID, JOB, RUN_COMMAND, SERVICE};
use crate::poll::{cancel_timers, reconcile};
use crate::run::run_command;
use crate::state::JobsState;

const RUN_DESCRIPTION: &str = "Run a shell command in the local project or the session's sandbox and return its output. Always provide a concise human-readable description. The command waits up to 30 seconds, or until the owner or a session above you messages you. Then it keeps running as a job and you are woken when it ends, so end your turn instead of polling it. The job tool reads a job's new output, shows its status and cancels it. Do not detach a command yourself (nohup, setsid, a trailing &): the job mechanism does that. timeout_ms stops the command after that many milliseconds (up to 7200000); a background job stopped by its timeout also wakes you.";

const JOB_DESCRIPTION: &str = "Manage commands that moved to the background. status shows one job (id) or all of this session's jobs with their state, running time and the end of their output; output reads the next page of new output (up to 8 KiB of text); call it again if the reply says more output is available; cancel stops a job; if the room is waiting for it, you receive a cancellation result once it stops. It starts nothing: use run_command for that.";

fn tool_defs() -> Vec<ToolDef> {
    let defs = vec![
        ToolDef {
            name: RUN_COMMAND.to_owned(),
            description: RUN_DESCRIPTION.to_owned(),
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
    ];
    #[cfg(any(feature = "native", test))]
    let defs = defs
        .into_iter()
        .chain([crate::code::definition(false)])
        .collect();
    defs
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
    #[cfg(any(feature = "native", test))]
    set_disabled_builtins(host, &[RUN_COMMAND, crate::code::CODE_EXEC]).await;
    #[cfg(not(any(feature = "native", test)))]
    set_disabled_builtins(host, &[RUN_COMMAND]).await;
    let _ = reconcile(host).await;
}

pub(crate) async fn unmounted(host: &dyn Host) {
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
        #[cfg(any(feature = "native", test))]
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
        exit_code: None,
    });
    encode(&res)
}
