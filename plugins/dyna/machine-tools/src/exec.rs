use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SessionTreeNode};
use nacho_kernel::{Context, KernelError, Payload};

use crate::manifest::SESSION_TREE_SERVICE;

pub(crate) async fn fetch_open_session(
    ctx: &Context,
    session_id: &str,
) -> Result<SessionTreeNode, KernelError> {
    if session_id.is_empty() || session_id.trim() != session_id {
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
                session_id: session_id.to_owned(),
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
