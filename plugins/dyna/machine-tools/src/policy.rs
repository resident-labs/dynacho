use nacho_kernel::{Context, InterceptOutcome, KernelError, Payload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tool::{TOOL_NAME, ToolArgs, resolve_eligible_machine, validate_run_args};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClassifyPayload {
    room_id: String,
    session_id: String,
    tool_name: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    decision: Option<Value>,
}

pub(crate) async fn classify(
    ctx: &Context,
    data: Payload,
) -> Result<InterceptOutcome, KernelError> {
    let mut payload: ClassifyPayload = data.parse_json()?;
    if payload.tool_name != TOOL_NAME {
        return Ok(InterceptOutcome::Pass(data));
    }
    if payload.arguments.get("action").and_then(Value::as_str) != Some("run") {
        return Ok(InterceptOutcome::Pass(data));
    }
    let args: ToolArgs = match serde_json::from_value(payload.arguments.clone()) {
        Ok(args) => args,
        Err(err) => {
            return halt_refuse(payload, "invalid_args", format!("invalid arguments: {err}"));
        }
    };
    let (machine_ref, command, cwd) = match validate_run_args(&args) {
        Ok(valid) => valid,
        Err((code, message)) => return halt_refuse(payload, &code, message),
    };
    let record = match resolve_eligible_machine(ctx, &payload.room_id, &machine_ref).await {
        Ok(record) => record,
        Err((code, message)) => return halt_refuse(payload, &code, message),
    };
    let target = format!(
        "{}@{}:{}",
        record.exec_ssh.user, record.exec_ssh.destination, record.exec_ssh.port,
    );
    let mut details = serde_json::Map::new();
    details.insert("target".to_owned(), json!(target));
    if let Some(dir) = cwd.as_deref() {
        details.insert("cwd".to_owned(), json!(dir));
    }
    details.insert("command".to_owned(), json!(command));
    let snapshot = serde_json::to_string(&record.exec_ssh.expected_peer())
        .map_err(|err| KernelError::plugin("encode", err.to_string()))?;
    payload.decision = Some(json!({
        "gate": {
            "kind": format!("machine.exec.{}", record.enrollment_id),
            "class": "delegated",
            "summary": format!("hostexec {} ({})", record.slug, record.enrollment_id),
            "card": {
                "title": format!("Run command on {}", record.slug),
                "body": "",
                "details": details,
            },
            "snapshot": snapshot,
        }
    }));
    Ok(InterceptOutcome::Halt(Payload::json(&payload)?))
}

fn halt_refuse(
    mut payload: ClassifyPayload,
    code: &str,
    message: String,
) -> Result<InterceptOutcome, KernelError> {
    payload.decision = Some(json!({
        "refuse": {
            "code": code,
            "message": message,
        }
    }));
    Ok(InterceptOutcome::Halt(Payload::json(&payload)?))
}
