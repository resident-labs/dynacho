use nacho_contracts::services;
use serde_json::{Value, json};

use super::{FakeHost, call, create, profile, seed};
use crate::manifest::{POOL_SERVICE, SERVICE};

fn complete_req(session: Option<&str>) -> Value {
    json!({
        "config": { "provider": SERVICE, "model": "ignored", "max_tokens": 512 },
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [],
        "stream_session_id": session,
    })
}

#[test]
fn resolve_names_the_profile_service_and_takes_the_window_from_the_catalog() {
    let host = FakeHost::new();
    seed(&host);
    let res = call(&host, "resolve", json!({ "name": "opus" })).unwrap();
    assert_eq!(res["model_config"]["provider"], SERVICE);
    assert_eq!(res["model_config"]["model"], "opus");
    assert!(res["model_config"]["api_key"].is_null());
    assert_eq!(res["model_config"]["reasoning_effort"], "high");
    assert_eq!(res["supports_vision"], true);
    assert_eq!(res["context_window"], 200_000);
    let lookup = host.calls_to(services::MODEL_CATALOG, "lookup").remove(0);
    assert_eq!(lookup["provider_id"], "anthropic");
    assert_eq!(lookup["model"], "claude-opus-4-5");
}

#[test]
fn resolve_takes_an_api_key_profiles_window_from_providers_without_its_key() {
    let host = FakeHost::new();
    seed(&host);
    let res = call(&host, "resolve", json!({ "name": "router" })).unwrap();
    assert_eq!(res["context_window"], 64_000);
    assert_eq!(res["supports_vision"], false);
    assert!(res["model_config"]["api_key"].is_null());
    assert_eq!(res["model_config"]["provider"], SERVICE);
}

#[test]
fn an_api_key_profile_without_a_key_is_not_ready() {
    let host = FakeHost {
        provider_ready: false,
        ..FakeHost::new()
    };
    seed(&host);
    let err = call(&host, "resolve", json!({ "name": "router" })).unwrap_err();
    assert_eq!(err.code, "provider_not_ready");
}

#[test]
fn an_accounts_profile_runs_on_the_pool_with_its_own_provider_and_model() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_1", "room_1", "opus");
    let res = call(&host, "complete", complete_req(Some("ses_1"))).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(POOL_SERVICE, "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "anthropic");
    assert_eq!(sent["config"]["model"], "claude-opus-4-5");
    assert_eq!(sent["config"]["reasoning_effort"], "high");
    assert_eq!(sent["config"]["max_tokens"], 512);
    assert_eq!(sent["stream_session_id"], "ses_1");
    assert!(host.calls_to(services::LLM, "complete").is_empty());
}

#[test]
fn an_opencode_go_accounts_profile_runs_on_the_pool_as_opencode_go() {
    let host = FakeHost::new();
    create(&host, profile("go", "opencode-go", "accounts", "glm-5.3"));
    host.add_session("ses_2", "room_1", "go");
    let res = call(&host, "complete", complete_req(Some("ses_2"))).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(POOL_SERVICE, "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "opencode-go");
    assert_eq!(sent["config"]["model"], "glm-5.3");
}

#[test]
fn an_api_key_profile_runs_on_the_host_llm_with_the_key_added_there() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_1", "room_1", "router");
    let res = call(&host, "complete", complete_req(Some("ses_1"))).unwrap();
    assert_eq!(res["content"], "from llm");
    let sent = host.calls_to(services::LLM, "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "anthropic");
    assert_eq!(sent["config"]["model"], "some/model");
    assert_eq!(sent["config"]["api_key"], "fake-key-for-tests");
    assert_eq!(sent["config"]["max_tokens"], 512);
    assert_eq!(sent["stream_session_id"], "ses_1");
}

#[test]
fn a_call_with_no_profile_to_run_on_fails_with_where_to_pick_one() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_none", "room_1", "");
    host.add_session("ses_gone", "room_1", "deleted");
    let none = call(&host, "complete", complete_req(Some("ses_none"))).unwrap_err();
    assert_eq!(none.code, "no_profile");
    assert!(
        none.message.contains(
            "session ses_none has no profile; set one with the session tool's set_profile"
        ),
        "{}",
        none.message
    );
    assert!(
        host.calls_to(crate::manifest::ROOMS_SERVICE, "list_rooms")
            .is_empty()
    );
    let gone = call(&host, "complete", complete_req(Some("ses_gone"))).unwrap_err();
    assert_eq!(gone.code, "profile_not_found");
    let anonymous = call(&host, "complete", complete_req(None)).unwrap_err();
    assert_eq!(anonymous.code, "no_session");
}

#[test]
fn a_box_call_runs_on_the_link_sessions_own_profile() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_box", "room_1", "opus");
    let mut payload = complete_req(Some("ses_other"));
    payload["config"]["model"] = json!("router");
    let env = json!({ "session_id": "ses_box", "room_id": "room_1", "payload": payload });
    let res = call(&host, "link_complete", env).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(POOL_SERVICE, "complete").remove(0);
    assert_eq!(sent["stream_session_id"], "ses_box");
}

#[test]
fn a_box_call_from_another_room_is_refused() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_box", "room_1", "opus");
    let env =
        json!({ "session_id": "ses_box", "room_id": "room_2", "payload": complete_req(None) });
    let err = call(&host, "link_complete", env).unwrap_err();
    assert_eq!(err.code, "unauthorized");
    assert!(host.calls_to(POOL_SERVICE, "complete").is_empty());
}

#[test]
fn an_api_key_never_reaches_the_caller_through_an_error() {
    let host = FakeHost::new();
    create(&host, profile("leaky", "gemini", "api_key", "leaky-model"));
    host.add_session("ses_box", "room_1", "leaky");
    let env =
        json!({ "session_id": "ses_box", "room_id": "room_1", "payload": complete_req(None) });
    let err = call(&host, "link_complete", env).unwrap_err();
    assert!(!err.message.contains("fake-key-for-tests"));
    assert!(err.message.contains("key=***"));
}
