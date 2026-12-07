use nacho_contracts::agent::SystemPromptPayload;
use nacho_kernel::{InterceptOutcome, Payload};
use serde_json::{Value, json};

use super::{FakeHost, call, create, profile, seed};
use crate::host::{block_on, decode};
use crate::manifest::{EDIT_KIND, ID};
use crate::prompt;

fn invoke(host: &FakeHost, arguments: Value) -> Value {
    call(
        host,
        "invoke_tool",
        json!({ "session_id": "ses_root", "tool_name": "profile", "arguments": arguments }),
    )
    .unwrap()
}

fn classify(host: &FakeHost, arguments: Value) -> InterceptOutcome {
    let payload = Payload::json(&json!({
        "room_id": "room_1",
        "session_id": "ses_worker",
        "tool_name": "profile",
        "arguments": arguments,
    }))
    .unwrap();
    block_on(crate::ops_policy::classify(host, payload)).unwrap()
}

#[test]
fn the_tool_lists_profiles_and_classify_passes_reads() {
    let host = FakeHost::new();
    seed(&host);
    assert!(matches!(classify(&host, json!({ "action": "list" })), InterceptOutcome::Pass(_)));
    assert!(matches!(
        classify(&host, json!({ "action": "get", "name": "opus" })),
        InterceptOutcome::Pass(_)
    ));
    let res = invoke(&host, json!({ "action": "list" }));
    assert_eq!(res["ok"], true);
    assert!(res["output"].as_str().unwrap().contains("claude-opus-4-5"));
}

#[test]
fn classify_gates_profile_edits_and_refuses_invalid_inputs() {
    let host = FakeHost::new();
    let InterceptOutcome::Halt(raw) = classify(
        &host,
        json!({ "action": "create", "profile": profile("opus", "anthropic", "claude-opus-4-5") }),
    ) else {
        panic!("expected gate for profile create");
    };
    let val: Value = raw.parse_json().unwrap();
    let gate = &val["decision"]["gate"];
    assert_eq!(gate["kind"], EDIT_KIND);
    assert_eq!(gate["class"], "delegated");
    assert_eq!(gate["card"]["title"], "Create profile opus");

    let InterceptOutcome::Halt(refused_raw) =
        classify(&host, json!({ "action": "remove", "name": " " }))
    else {
        panic!("expected refuse for empty remove name");
    };
    let refused: Value = refused_raw.parse_json().unwrap();
    assert_eq!(refused["decision"]["refuse"]["code"], "invalid_input");

    let res = invoke(
        &host,
        json!({ "action": "create", "profile": profile("opus", "anthropic", "claude-opus-4-5") }),
    );
    assert_eq!(res["ok"], true);
    assert_eq!(
        call(&host, "list", json!({})).unwrap()["profiles"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn update_through_tool(host: &FakeHost, profile: Value) -> Value {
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
fn tool_remove_deletes_unused_profile_directly() {
    let host = FakeHost::new();
    seed(&host);
    let res = invoke(&host, json!({ "action": "remove", "name": "sol" }));
    assert_eq!(res["ok"], true, "{res}");
    let listed = call(&host, "list", json!({})).unwrap();
    assert_eq!(listed["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(listed["profiles"][0]["name"], "opus");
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
