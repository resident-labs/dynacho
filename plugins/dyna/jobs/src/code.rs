use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::exec::ExecBackendHint;
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode};
use crate::run::{RunArgs, RunSpec, run_job};
use crate::state::JobsState;
use crate::store::JobKind;

pub(crate) const CODE_EXEC: &str = "code_exec";

#[derive(Deserialize)]
struct CodeArgs {
    #[serde(alias = "command")]
    code: String,
    description: Option<String>,
    cwd: Option<String>,
    language: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    backend: ExecBackendHint,
}

pub(crate) fn definition() -> ToolDef {
    ToolDef {
        name: CODE_EXEC.to_owned(),
        description: r#"In a Linux sandbox, choose `"language": "js"` for JavaScript or `"language": "sh"` for shell commands. JavaScript supports top-level await and return and the workspace helpers read_file, write_file, edit_file, list_files, search_files (case-insensitive literal text), and run_command. Use grep -E or rg in the shell for patterns. Sandbox code uses the same job contract as run_command: it moves to the background after 30 seconds or when the owner or a session above you messages you. You are woken when it ends."#.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "code": { "type": "string", "description": "Code or shell script to run" },
                "description": { "type": "string", "description": "Short description of what the code does" },
                "language": {
                    "type": "string",
                    "enum": ["js", "sh"],
                    "description": "Choose js for JavaScript or sh for shell commands."
                },
                "cwd": { "type": "string", "description": "Starting directory in the sandbox; omit to use its workspace" },
                "timeout_ms": { "type": "integer", "description": "Optional timeout in milliseconds" },
                "backend": { "type": "string", "enum": ["auto", "container"] }
            },
            "required": ["code", "description", "language"]
        }),
    }
}

pub(crate) async fn invoke(
    state: &JobsState,
    host: &dyn Host,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: CodeArgs = decode(arguments)?;
    if args.code.trim().is_empty() {
        return Err(HostError::new("invalid", "code must not be empty"));
    }
    if matches!(
        args.backend,
        ExecBackendHint::Isolate | ExecBackendHint::LocalWasm
    ) {
        return Err(HostError::new(
            "sandbox_jobs_unavailable",
            "the detached runner requires a Linux sandbox, not an isolate",
        ));
    }
    let (script, kind) = match args.language.as_deref().unwrap_or("js") {
        "js" | "javascript" => {
            let (source, kind) = if crate::boxed_tools::available(host).await {
                (
                    sandbox_codemode::node_source_with_tools(&args.code),
                    JobKind::BoxedScript,
                )
            } else {
                (
                    sandbox_codemode::node_source(&args.code),
                    JobKind::Workspace,
                )
            };
            (Some(node_script(&source)), kind)
        }
        "sh" | "shell" | "bash" => (None, JobKind::Workspace),
        language => {
            return Err(HostError::new(
                "invalid",
                format!("unsupported sandbox language '{language}'; use js or sh"),
            ));
        }
    };
    run_job(
        state,
        host,
        RunSpec {
            session_id,
            args: RunArgs {
                command: args.code,
                cwd: args.cwd,
                description: args.description,
                timeout_ms: args
                    .timeout_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
            },
            script,
            kind,
        },
    )
    .await
}

fn node_script(source: &str) -> String {
    let source = STANDARD.encode(source);
    format!(
        "command -v node >/dev/null || {{ echo 'Sandbox JavaScript requires Node.js'; exit 127; }}; printf %s {source} | base64 -d >\"$d/code.cjs\" && exec node \"$d/code.cjs\""
    )
}
