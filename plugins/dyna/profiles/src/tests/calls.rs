use dyna_accounts_contracts::{AccountProvider, AuthKind};
use nacho_contracts::services;
use serde_json::{Value, json};

use super::{FakeHost, TEST_POOL_SERVICE, call, create, profile, seed};
use crate::manifest::SERVICE;

pub(super) fn complete_req(session: Option<&str>) -> Value {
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
fn an_accounts_profile_runs_on_the_pool_with_its_own_provider_and_model() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_1", "room_1", "opus");
    let res = call(&host, "complete", complete_req(Some("ses_1"))).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(TEST_POOL_SERVICE, "complete").remove(0);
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
    create(&host, profile("go", "opencode-go", "glm-5.3"));
    host.add_session("ses_2", "room_1", "go");
    let res = call(&host, "complete", complete_req(Some("ses_2"))).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(TEST_POOL_SERVICE, "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "opencode-go");
    assert_eq!(sent["config"]["model"], "glm-5.3");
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
        host.calls_to(
            dyna_session_contracts::SESSION_TREE,
            dyna_session_contracts::METHOD_LIST_NODES,
        )
        .is_empty()
    );
    let gone = call(&host, "complete", complete_req(Some("ses_gone"))).unwrap_err();
    assert_eq!(gone.code, "profile_not_found");
}

#[test]
fn background_completion_requires_a_pinned_account_and_uses_the_requested_profile() {
    let host = FakeHost::new();
    seed(&host);
    let mut req = complete_req(None);
    req["config"]["model"] = json!("sol");
    for account in [Value::Null, json!("  "), json!("default")] {
        req["config"]["account_id"] = account;
        let err = call(&host, "complete", req.clone()).unwrap_err();
        assert_eq!(err.code, "missing_pinned_account");
    }
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());

    req["config"]["account_id"] = json!("o1");
    let res = call(&host, "complete", req).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(TEST_POOL_SERVICE, "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "openai");
    assert_eq!(sent["config"]["model"], "gpt-5-codex");
    assert_eq!(sent["config"]["account_id"], "o1");
    assert!(sent["stream_session_id"].is_null());
}

#[test]
fn a_box_call_runs_on_the_link_sessions_own_profile() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_box", "room_1", "opus");
    let mut payload = complete_req(Some("ses_other"));
    payload["config"]["model"] = json!("sol");
    let env = json!({ "session_id": "ses_box", "room_id": "room_1", "payload": payload });
    let res = call(&host, "link_complete", env).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(TEST_POOL_SERVICE, "complete").remove(0);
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
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());
}

#[test]
fn complete_routes_to_the_providers_registered_service() {
    let host = FakeHost::new();
    host.set_account_providers(vec![AccountProvider {
        id: "custom-vendor".to_owned(),
        name: "Custom Vendor".to_owned(),
        icon: "sparkles".to_owned(),
        service: "service.custom_vendor".to_owned(),
        runtime_id: None,
        auth_kind: AuthKind::ApiKey,
        capabilities: Vec::new(),
    }]);
    create(&host, profile("custom", "custom-vendor", "custom-1"));
    host.add_session("ses_c", "room_1", "custom");
    let res = call(&host, "complete", complete_req(Some("ses_c"))).unwrap();
    assert_eq!(res["content"], "from service.custom_vendor");
    let sent = host.calls_to("service.custom_vendor", "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "custom-vendor");
    assert_eq!(sent["config"]["model"], "custom-1");
}

#[test]
fn complete_falls_back_to_request_model_when_session_is_not_in_a_room() {
    let host = FakeHost::new();
    seed(&host);
    let mut req = complete_req(Some("ses_standalone"));
    req["config"]["model"] = json!("sol");
    let res = call(&host, "complete", req).unwrap();
    assert_eq!(res["content"], "from pool");
    let sent = host.calls_to(TEST_POOL_SERVICE, "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "openai");
    assert_eq!(sent["config"]["model"], "gpt-5-codex");
}

#[test]
fn resolve_bounds_the_catalog_window_with_the_profile_budget() {
    for (catalog_window, budget, expected) in [
        (Some(200_000), Some(100_000), Some(100_000)),
        (Some(200_000), Some(300_000), Some(200_000)),
        (Some(200_000), None, Some(200_000)),
        (None, Some(100_000), Some(100_000)),
        (None, None, None),
    ] {
        let mut host = FakeHost::new();
        host.catalog_window = catalog_window;
        let mut profile = profile("bounded", "openai", "mock");
        if let Some(budget) = budget {
            profile["context_budget"] = json!(budget);
        }
        create(&host, profile);
        let res = call(&host, "resolve", json!({ "name": "bounded" })).unwrap();
        assert_eq!(
            res.get("context_window"),
            expected.map(|n| json!(n)).as_ref()
        );
        assert_eq!(res["supports_vision"], true);
    }
}

#[test]
fn zero_context_budget_is_rejected() {
    let host = FakeHost::new();
    let mut profile = profile("bounded", "openai", "mock");
    profile["context_budget"] = json!(0);
    let err = super::edit(&host, json!({ "action": "create", "profile": profile })).unwrap_err();
    assert_eq!(err.code, "invalid_profile");
    assert!(err.message.contains("context_budget"));
}
