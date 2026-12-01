use serde::Deserialize;
use serde_json::{Value, json};

use crate::edit::apply_edit;
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{EDIT_KIND, ID, OPS_SERVICE, SERVICE};
use crate::models::{Edit, ExecuteApprovedReq};

#[derive(Debug, Deserialize)]
struct SubmitRes {
    operation: OperationView,
}

#[derive(Debug, Deserialize)]
struct OperationView {
    id: String,
    state: String,
    #[serde(default)]
    result: Option<ResultView>,
}

#[derive(Debug, Deserialize)]
struct ResultView {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    output: Value,
}

pub(crate) struct Caller<'a> {
    pub session_id: &'a str,
    pub room_id: &'a str,
}

pub(crate) async fn submit_edit<H: Host + ?Sized>(
    host: &H,
    caller: &Caller<'_>,
    edit: &Edit,
) -> Result<Value, HostError> {
    let payload = json!({
        "plugin_id": ID,
        "kind": EDIT_KIND,
        "room_id": caller.room_id,
        "actor": { "kind": "session", "session": caller.session_id },
        "args": encode(edit)?,
        "summary": summary(edit),
        "class": "delegated",
        "execute_service": SERVICE,
    });
    let res: SubmitRes = call_json(host, OPS_SERVICE, "op_submit", &payload).await?;
    let op = res.operation;
    match op.state.as_str() {
        "done" => Ok(op.result.map(|r| r.output).unwrap_or(Value::Null)),
        "pending" => Err(HostError::new(
            "approval_pending",
            format!(
                "request {} waits for a session above you with authority over {EDIT_KIND}",
                op.id
            ),
        )),
        state => Err(HostError::new(
            "edit_failed",
            format!(
                "request {} ended {state}: {}",
                op.id,
                op.result.map(|r| r.summary).unwrap_or_default()
            ),
        )),
    }
}

fn summary(edit: &Edit) -> String {
    match edit {
        Edit::Create { profile } => format!("Create profile {}", profile.name),
        Edit::Update { profile } => format!("Update profile {}", profile.name),
        Edit::Remove { name } => format!("Remove profile {name}"),
        Edit::SetRoomDefault {
            profile: Some(name),
        } => {
            format!("Make {name} the room's default profile")
        }
        Edit::SetRoomDefault { profile: None } => "Clear the room's default profile".to_owned(),
        Edit::SetHostDefault {
            profile: Some(name),
        } => format!("Make {name} the host's default profile"),
        Edit::SetHostDefault { profile: None } => "Clear the host's default profile".to_owned(),
    }
}

pub(crate) async fn execute_approved<H: Host + ?Sized>(
    host: &H,
    req: ExecuteApprovedReq,
) -> Result<Value, HostError> {
    if req.requested_by != ID {
        return Err(HostError::new(
            "forbidden",
            format!(
                "execute_approved requested_by '{}' is not '{ID}'",
                req.requested_by
            ),
        ));
    }
    if req.kind != EDIT_KIND {
        return Err(HostError::new(
            "unknown_kind",
            format!("unsupported approved kind '{}'", req.kind),
        ));
    }
    let edit: Edit = decode(req.args)?;
    apply_edit(host, &req.room_id, edit).await
}
