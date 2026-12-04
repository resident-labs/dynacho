use nacho_contracts::agent::SystemPromptPayload;
use serde_json::{Value, json};

use super::{FakeHost, call, create, profile, seed};
use crate::host::{block_on, decode};
use crate::manifest::{EDIT_KIND, ID, SERVICE, TOPIC_APPROVAL_CHECK};
use crate::prompt;

fn invoke(host: &FakeHost, arguments: Value) -> Value {
    call(
        host,
        "invoke_tool",
        json!({ "session_id": "ses_root", "tool_name": "profile", "arguments": arguments }),
    )
    .unwrap()
}

#[test]
fn the_tool_lists_profiles_without_asking_ops() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_root", "room_1", "opus");
    let res = invoke(&host, json!({ "action": "list" }));
    assert_eq!(res["ok"], true);
    assert!(res["output"].as_str().unwrap().contains("claude-opus-4-5"));
    assert!(host.emits_to(TOPIC_APPROVAL_CHECK).is_empty());
}

#[test]
fn a_tool_edit_is_a_profiles_edit_request_for_ops() {
    let host = FakeHost::new();
    host.add_session("ses_root", "room_1", "opus");
    let res = invoke(
        &host,
        json!({ "action": "create", "profile": profile("opus", "anthropic", "claude-opus-4-5") }),
    );
    assert_eq!(res["ok"], true);
    let submitted = host.emits_to(TOPIC_APPROVAL_CHECK).remove(0);
    assert_eq!(submitted["kind"], EDIT_KIND);
    assert_eq!(submitted["plugin_id"], ID);
    assert_eq!(submitted["room_id"], "room_1");
    assert_eq!(
        submitted["actor"],
        json!({ "kind": "session", "session": "ses_root" })
    );
    assert_eq!(submitted["class"], "delegated");
    assert_eq!(submitted["execute_service"], SERVICE);
    assert_eq!(submitted["args"]["action"], "create");
    assert_eq!(
        call(&host, "list", json!({})).unwrap()["profiles"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn update_through_tool(host: &FakeHost, profile: Value) -> Value {
    host.add_session("ses_root", "room_1", "sol");
    let res = invoke(host, json!({ "action": "update", "profile": profile }));
    assert_eq!(res["ok"], true, "{res}");

    let writes = host.calls_to(nacho_contracts::services::STORAGE, "kv_put");
    let stored = writes.last().unwrap()["value"].clone();
    let receipt: Value = serde_json::from_str(res["output"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["profile"], stored);
    let saved = call(host, "get", json!({ "name": "sol" })).unwrap();
    assert_eq!(receipt, saved);
    stored
}

#[test]
fn tool_update_with_zero_limits_stores_neither_field() {
    let host = FakeHost::new();
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    create(&host, sol.clone());
    sol["max_concurrent"] = json!(0);
    sol["context_budget"] = json!(0);
    let stored = update_through_tool(&host, sol);
    assert!(stored.get("max_concurrent").is_none());
    assert!(stored.get("context_budget").is_none());
}

#[test]
fn tool_update_preserves_positive_limits() {
    let host = FakeHost::new();
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    create(&host, sol.clone());
    sol["max_concurrent"] = json!(4);
    sol["context_budget"] = json!(256_000);
    let mut request = sol.clone();
    request["description"] = json!("  for tests  ");
    let stored = update_through_tool(&host, request);
    assert_eq!(stored, sol);
}

#[test]
fn tool_get_and_whole_profile_update_preserve_codemode_only() {
    let host = FakeHost::new();
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    sol["codemode_only"] = json!(true);
    create(&host, sol);
    host.add_session("ses_root", "room_1", "sol");
    let schema = crate::tools::tool_def().parameters;
    assert_eq!(
        schema["properties"]["profile"]["properties"]["codemode_only"]["type"],
        "boolean"
    );
    let read = invoke(&host, json!({"action": "get", "name": "sol"}));
    assert_eq!(read["ok"], true);
    let mut update: Value = serde_json::from_str(read["output"].as_str().unwrap()).unwrap();
    assert_eq!(update["codemode_only"], true);
    update["description"] = json!("new description");
    assert_eq!(update_through_tool(&host, update.clone()), update);
}

#[test]
fn tool_update_with_zero_budget_clears_the_existing_budget() {
    let host = FakeHost::new();
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    sol["context_budget"] = json!(256_000);
    create(&host, sol.clone());
    sol["context_budget"] = json!(0);
    let stored = update_through_tool(&host, sol);
    assert!(stored.get("context_budget").is_none());
    assert_eq!(stored["max_concurrent"], 2);
}

#[test]
fn a_pending_edit_tells_the_caller_it_waits() {
    let host = FakeHost {
        op_state: "pending",
        ..FakeHost::new()
    };
    host.add_session("ses_worker", "room_1", "");
    let res = call(
        &host,
        "invoke_tool",
        json!({
            "session_id": "ses_worker",
            "tool_name": "profile",
            "arguments": { "action": "remove", "name": "opus" }
        }),
    )
    .unwrap();
    assert_eq!(res["ok"], false);
    assert!(
        res["summary"]
            .as_str()
            .unwrap()
            .contains("approval_pending")
    );
    assert!(res["output"].as_str().unwrap().contains("op_1"));
}

#[test]
fn an_unhandled_edit_fails_closed_with_approval_required() {
    let host = FakeHost {
        op_state: "",
        ..FakeHost::new()
    };
    host.add_session("ses_worker", "room_1", "");
    let res = call(
        &host,
        "invoke_tool",
        json!({
            "session_id": "ses_worker",
            "tool_name": "profile",
            "arguments": { "action": "remove", "name": "opus" }
        }),
    )
    .unwrap();
    assert_eq!(res["ok"], false);
    assert!(
        res["summary"]
            .as_str()
            .unwrap()
            .contains("approval_required")
    );
}

#[test]
fn an_approved_edit_is_applied_in_the_ops_room() {
    let host = FakeHost::new();
    seed(&host);
    let req = json!({
        "op_id": "op_1",
        "kind": EDIT_KIND,
        "room_id": "room_1",
        "actor": { "kind": "session", "session": "ses_root" },
        "args": { "action": "remove", "name": "sol" },
        "requested_by": ID,
    });
    call(&host, "execute_approved", req).unwrap();
    let listed = call(&host, "list", json!({})).unwrap();
    assert_eq!(listed["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(listed["profiles"][0]["name"], "opus");
}

#[test]
fn execute_approved_refuses_requests_it_did_not_make() {
    let host = FakeHost::new();
    let req = json!({
        "op_id": "op_1",
        "kind": EDIT_KIND,
        "room_id": "room_1",
        "actor": { "kind": "owner" },
        "args": { "action": "remove", "name": "sol" },
        "requested_by": "dyna.rooms",
    });
    let err = call(&host, "execute_approved", req).unwrap_err();
    assert_eq!(err.code, "forbidden");
}

fn prompt_for(host: &FakeHost) -> SystemPromptPayload {
    let input = json!({ "session_id": "ses_1", "base": "base", "sections": [] });
    decode(block_on(prompt::on_system_prompt(host, input)).unwrap()).unwrap()
}

#[test]
fn the_prompt_section_lists_profiles_with_their_ratings() {
    let host = FakeHost::new();
    assert!(prompt_for(&host).sections.is_empty());
    seed(&host);
    let payload = prompt_for(&host);
    assert_eq!(payload.sections.len(), 1);
    let section = &payload.sections[0];
    assert_eq!(section.id, ID);
    assert!(section.content.starts_with("<dyna_profiles>"));
    assert!(section.content.contains(
        "opus: taste 8, diagnostics 7, intelligence 9, cost 3; max concurrent 2; for tests"
    ));
}

#[test]
fn the_tool_refuses_a_call_without_a_session() {
    let host = FakeHost::new();
    let err = call(
        &host,
        "invoke_tool",
        json!({ "session_id": " ", "tool_name": "profile", "arguments": { "action": "list" } }),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_input");
}

#[test]
fn a_box_gets_the_profile_tool_through_the_link() {
    let host = FakeHost::new();
    let defs = call(&host, "link_tool_defs", Value::Null).unwrap();
    assert_eq!(defs[0]["name"], "profile");
}
