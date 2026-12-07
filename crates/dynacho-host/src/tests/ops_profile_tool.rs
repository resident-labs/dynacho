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
