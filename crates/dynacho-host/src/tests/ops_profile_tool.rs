use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::Payload;
use serde_json::{Value, json};

use crate::{DynachoHost, PluginsConfig};

async fn call_json(host: &DynachoHost, service: &str, method: &str, input: Value) -> Value {
    let out = host
        .kernel
        .call_service(service, method, Payload::json(&input).unwrap())
        .await
        .unwrap();
    if out.body.is_empty() {
        Value::Null
    } else {
        out.parse_json().unwrap()
    }
}

async fn invoke_tool(
    host: &DynachoHost,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let out = host
        .kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: session_id.to_owned(),
                tool_name: tool_name.to_owned(),
                arguments,
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    out.parse_json().unwrap()
}

async fn setup_room_with_lead(host: &DynachoHost) -> (String, String) {
    let _ = call_json(
        host,
        "service.dyna_profiles",
        "create",
        json!({
            "profile": {
                "name": "neon",
                "provider": "antigravity",
                "model": "gemini-2.5-pro"
            }
        }),
    )
    .await;
    let room = call_json(
        host,
        "service.dyna_rooms",
        "create_room",
        json!({ "name": "profiles-e2e", "root_name": "root", "root_profile": "neon" }),
    )
    .await;
    let room_id = room["room"]["id"].as_str().unwrap().to_owned();
    let root_id = room["root_session"]["id"].as_str().unwrap().to_owned();
    let lead = call_json(
        host,
        "service.dyna_rooms",
        "start_session",
        json!({
            "room_id": &room_id,
            "name": "lead",
            "parent": &root_id,
            "profile": "neon"
        }),
    )
    .await;
    (room_id, lead["session"]["id"].as_str().unwrap().to_owned())
}

async fn gate_approve_and_retry(host: &DynachoHost, room_id: &str, lead_id: &str, args: Value) {
    let halted = invoke_tool(host, lead_id, "profile", args.clone()).await;
    assert!(halted.ok && halted.summary.starts_with("requested ("), "{halted:?}");
    let listed =
        call_json(host, "service.dyna_ops", "op_list", json!({ "room_id": room_id })).await;
    let ops = listed["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 1, "expected 1 pending op, got {ops:?}");
    assert_eq!(ops[0]["kind"], "profiles.edit");
    assert_eq!(ops[0]["tool_name"], "profile");
    let op_id = ops[0]["id"].as_str().unwrap().to_owned();
    let decided = call_json(
        host,
        "service.dyna_ops",
        "op_decide",
        json!({ "id": op_id, "decision": "allow" }),
    )
    .await;
    assert_eq!(decided["operation"]["state"], "approved");
    let retried = invoke_tool(host, lead_id, "profile", args).await;
    assert!(retried.ok, "{}", retried.output);
}

#[tokio::test]
async fn mounted_profile_tool_gates_create_update_remove_via_ops_classify() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let (room_id, lead_id) = setup_room_with_lead(&host).await;

    let listed = invoke_tool(&host, &lead_id, "profile", json!({ "action": "list" })).await;
    assert!(listed.ok, "{}", listed.output);

    let bad_create = invoke_tool(
        &host,
        &lead_id,
        "profile",
        json!({
            "action": "create",
            "profile": {
                "name": "",
                "provider": "antigravity",
                "model": "gemini-2.5-pro"
            }
        }),
    )
    .await;
    assert!(!bad_create.ok);
    let after_bad =
        call_json(&host, "service.dyna_ops", "op_list", json!({ "room_id": &room_id })).await;
    assert!(after_bad["operations"].as_array().unwrap().is_empty());

    gate_approve_and_retry(
        &host,
        &room_id,
        &lead_id,
        json!({
            "action": "create",
            "profile": {
                "name": "custom-e2e",
                "provider": "antigravity",
                "model": "gemini-2.5-pro"
            }
        }),
    )
    .await;
    gate_approve_and_retry(
        &host,
        &room_id,
        &lead_id,
        json!({
            "action": "update",
            "profile": {
                "name": "custom-e2e",
                "provider": "antigravity",
                "model": "gemini-2.5-flash"
            }
        }),
    )
    .await;
    gate_approve_and_retry(
        &host,
        &room_id,
        &lead_id,
        json!({ "action": "remove", "name": "custom-e2e" }),
    )
    .await;
}

async fn invoke_tool_raw(
    host: &DynachoHost,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, nacho_kernel::KernelError> {
    let out = host
        .kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: session_id.to_owned(),
                tool_name: tool_name.to_owned(),
                arguments,
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await?;
    out.parse_json()
}

fn assert_rejected(res: Result<InvokeToolRes, nacho_kernel::KernelError>, label: &str) {
    match res {
        Err(_) => {}
        Ok(tool_res) => assert!(!tool_res.ok, "{label} unexpectedly succeeded: {tool_res:?}"),
    }
}

fn bypass_calls(lead_id: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "profile",
            json!({
                "action": "create",
                "profile": { "name": "bypass", "provider": "antigravity", "model": "gemini-2.5-pro" }
            }),
        ),
        (
            "profile",
            json!({
                "action": "update",
                "profile": { "name": "neon", "provider": "antigravity", "model": "gemini-2.5-flash" }
            }),
        ),
        ("profile", json!({ "action": "remove", "name": "neon" })),
        (
            "session",
            json!({ "action": "start", "name": "bypass-child", "profile": "neon" }),
        ),
        (
            "session",
            json!({ "action": "move", "session": lead_id, "new_parent": lead_id }),
        ),
        (
            "session",
            json!({ "action": "set_profile", "session": lead_id, "profile": "neon" }),
        ),
        ("session", json!({ "action": "close", "session": lead_id })),
    ]
}

#[tokio::test]
async fn mounted_profile_and_session_tools_reject_unknown_padded_and_closed_sessions() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let (room_id, lead_id) = setup_room_with_lead(&host).await;
    let closed_child = call_json(
        &host,
        "service.dyna_rooms",
        "start_session",
        json!({
            "room_id": &room_id,
            "name": "closed-worker",
            "parent": &lead_id,
            "profile": "neon"
        }),
    )
    .await;
    let closed_id = closed_child["session"]["id"].as_str().unwrap().to_owned();
    let _ = call_json(
        &host,
        "service.dyna_rooms",
        "close_session",
        json!({ "room_id": &room_id, "session_id": &closed_id }),
    )
    .await;

    let padded = format!(" {lead_id} ");
    for caller in ["ses_unknown", padded.as_str(), closed_id.as_str()] {
        for (tool, args) in bypass_calls(&lead_id) {
            assert_rejected(
                invoke_tool_raw(&host, caller, tool, args).await,
                &format!("{tool} by {caller:?}"),
            );
        }
    }

    let profiles = call_json(&host, "service.dyna_profiles", "list", json!({})).await;
    assert_eq!(profiles["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(profiles["profiles"][0]["model"], "gemini-2.5-pro");
    let sessions = call_json(
        &host,
        "service.dyna_rooms",
        "list_sessions",
        json!({ "room_id": &room_id }),
    )
    .await;
    assert!(
        !sessions["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["session"]["name"] == "bypass-child")
    );
}
