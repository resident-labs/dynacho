use serde::Deserialize;
use serde_json::{Value, json};

use crate::edit::apply_edit;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{EDIT_KIND, ID, SERVICE, TOPIC_APPROVAL_CHECK};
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
    let value = host.emit_intercept(TOPIC_APPROVAL_CHECK, payload).await?;
    let res: SubmitRes = decode(value).map_err(|_| {
        HostError::new(
            "approval_required",
            format!("action '{EDIT_KIND}' requires approval"),
        )
    })?;
    let op = res.operation;
    match op.state.as_str() {
        "done" => Ok(op.result.map(|r| r.output).unwrap_or(Value::Null)),
        "pending" => {
            let mut error = HostError::new(
            "approval_pending",
            format!(
                "request {} waits for a session above you with authority over {EDIT_KIND}",
                op.id
            ),
            );
            error.request_id = Some(op.id);
            Err(error)
        }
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
    apply_edit(host, edit).await
}
