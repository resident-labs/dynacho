use dyna_session_contracts::{
    BoxedRequestStatus, BoxedToolCall, TOPIC_BOXED_REQUEST_STATUS, TOPIC_BOXED_TOOL_CALL,
};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};

pub(crate) struct DispatchScope<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) run_id: &'a str,
    pub(crate) exclusions: &'a [String],
}

pub(crate) async fn dispatch_tool_request(
    host: &dyn Host,
    scope: &DispatchScope<'_>,
    method: &str,
    params: Value,
) -> Result<Value, HostError> {
    match method {
        "tools/list" => {
            list_boxed_tools(host, scope.session_id, scope.run_id, scope.exclusions).await
        }
        "tools/call" => {
            call_boxed_tool(
                host,
                scope.session_id,
                scope.run_id,
                scope.exclusions,
                params,
            )
            .await
        }
        "requests/status" => request_status(host, scope.session_id, params).await,
        _ => Err(HostError::new(
            "method_not_found",
            format!("unknown boxed tools method {method}"),
        )),
    }
}

async fn list_boxed_tools(
    host: &dyn Host,
    session_id: &str,
    run_id: &str,
    exclusions: &[String],
) -> Result<Value, HostError> {
    let req = ListToolsReq {
        session_id: Some(session_id.to_owned()),
        parent_call_id: Some(run_id.to_owned()),
    };
    let mut listed: ListToolsRes = call_json(host, services::TOOLS, "list_defs", &req).await?;
    listed
        .tools
        .retain(|def| !tool_is_excluded(&def.name, exclusions));
    let tools: Vec<Value> = listed
        .tools
        .into_iter()
        .map(|def| {
            json!({
                "name": def.name,
                "description": def.description,
                "inputSchema": def.parameters,
            })
        })
        .collect();
    Ok(json!({ "tools": tools }))
}

async fn call_boxed_tool(
    host: &dyn Host,
    session_id: &str,
    run_id: &str,
    exclusions: &[String],
    params: Value,
) -> Result<Value, HostError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return Err(HostError::new("invalid_params", "tool name is required"));
    }
    if tool_is_excluded(&name, exclusions) {
        return Err(HostError::new(
            "tool_excluded",
            format!("tool '{name}' is excluded for this session"),
        ));
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    authorize_call(host, session_id, &name, &arguments).await?;
    let invoke_req = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: name,
        arguments,
        parent_call_id: Some(run_id.to_owned()),
    };
    let res: InvokeToolRes = call_json(host, services::TOOLS, "invoke", &invoke_req).await?;
    encode(&res)
}

async fn authorize_call(
    host: &dyn Host,
    session_id: &str,
    tool_name: &str,
    arguments: &Value,
) -> Result<(), HostError> {
    let call = BoxedToolCall {
        session_id: session_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments: arguments.clone(),
        denial: None,
    };
    let reply = host.emit(TOPIC_BOXED_TOOL_CALL, encode(&call)?).await?;
    if reply.is_null() {
        return Ok(());
    }
    match decode::<BoxedToolCall>(reply)?.denial {
        Some(denial) => Err(HostError::new("tool_excluded", denial)),
        None => Ok(()),
    }
}

async fn request_status(
    host: &dyn Host,
    session_id: &str,
    params: Value,
) -> Result<Value, HostError> {
    #[derive(Deserialize)]
    struct Params {
        id: String,
    }

    let Params { id } = decode(params)?;
    let query = BoxedRequestStatus {
        session_id: session_id.to_owned(),
        id,
        outcome: None,
    };
    let reply = host
        .emit(TOPIC_BOXED_REQUEST_STATUS, encode(&query)?)
        .await?;
    let status: BoxedRequestStatus = decode(reply)?;
    if status.session_id != query.session_id || status.id != query.id {
        return Err(HostError::new(
            "request_status_mismatch",
            "Request status did not match this query.",
        ));
    }
    let outcome = status.outcome.ok_or_else(|| {
        HostError::new(
            "request_status_unavailable",
            "Request status is unavailable.",
        )
    })?;
    encode(&outcome)
}

fn tool_is_excluded(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(prefix) = trimmed.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == trimmed
        }
    })
}
