use nacho_kernel::{InterceptOutcome, KernelError, Payload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::edit;
use crate::host::{Host, HostError, decode};
use crate::manifest::EDIT_KIND;
use crate::models::{Edit, valid_name};
use crate::tools::{TOOL_NAME, ToolArgs, parse_edit};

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

pub(crate) async fn classify<H: Host + ?Sized>(
    host: &H,
    data: Payload,
) -> Result<InterceptOutcome, KernelError> {
    let payload: ClassifyPayload = data.parse_json()?;
    if payload.tool_name != TOOL_NAME {
        return Ok(InterceptOutcome::Pass(data));
    }
    match classify_profile(host, &payload.arguments).await {
        Ok(Some(edit)) => halt_gate(payload, &edit),
        Ok(None) => Ok(InterceptOutcome::Pass(data)),
        Err(err) => halt_refuse(payload, &err.code, err.message),
    }
}

async fn classify_profile<H: Host + ?Sized>(
    host: &H,
    arguments: &Value,
) -> Result<Option<Edit>, HostError> {
    let args: ToolArgs = decode(arguments.clone())?;
    match args.action.as_str() {
        "list" | "get" => Ok(None),
        "create" | "update" | "remove" => {
            let edit = parse_edit(host, args).await?;
            let edit = match edit {
                Edit::Create { profile } => Edit::Create {
                    profile: edit::validate_profile(host, profile).await?,
                },
                Edit::Update { profile } => Edit::Update {
                    profile: edit::validate_profile(host, profile).await?,
                },
                Edit::Remove { name } => Edit::Remove {
                    name: valid_name(&name)?,
                },
            };
            Ok(Some(edit))
        }
        other => Err(HostError::new(
            "unknown_action",
            format!("unknown action '{other}'"),
        )),
    }
}

fn halt_gate(mut payload: ClassifyPayload, edit: &Edit) -> Result<InterceptOutcome, KernelError> {
    let (title, body, details) = match edit {
        Edit::Create { profile } => (
            format!("Create profile {}", profile.name),
            format!("{} / {}", profile.provider, profile.model),
            json!({ "action": "create", "profile": profile }),
        ),
        Edit::Update { profile } => (
            format!("Update profile {}", profile.name),
            format!("{} / {}", profile.provider, profile.model),
            json!({ "action": "update", "profile": profile }),
        ),
        Edit::Remove { name } => (
            format!("Remove profile {name}"),
            name.clone(),
            json!({ "action": "remove", "name": name }),
        ),
    };
    payload.decision = Some(json!({
        "gate": {
            "kind": EDIT_KIND,
            "class": "delegated",
            "summary": title,
            "card": {
                "title": title,
                "body": body,
                "details": details,
            },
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
