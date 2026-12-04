use std::sync::Arc;

use serde_json::{Value, json};

use crate::host::{Host, HostError, decode};
use crate::ops::{self, PluginState, Principal};
use crate::repo_registry;

pub(crate) async fn unit_method(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    call: (&str, Value),
) -> Result<Value, HostError> {
    let (method, input) = call;
    match method {
        "pr_untrack" => ops::pr_untrack(host.as_ref(), principal, decode(input)?).await?,
        "issue_untrack" => ops::issue_untrack(host.as_ref(), principal, decode(input)?).await?,
        "register_repo" => repo_registry::register_repo(host.as_ref(), decode(input)?).await?,
        "unregister_repo" => {
            repo_registry::unregister_repo(host.as_ref(), decode(input)?).await?;
        }
        "set_repo_pr_events" => {
            if principal.is_session() {
                return Err(HostError::new("forbidden", "owner-only method"));
            }
            repo_registry::set_repo_pr_events(host.as_ref(), decode(input)?).await?;
        }
        "poll" => ops::poll(state, host).await?,
        other => {
            return Err(HostError::new(
                "unknown_method",
                format!("unknown method '{other}'"),
            ));
        }
    }
    Ok(json!({ "ok": true }))
}
