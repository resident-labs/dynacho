use std::sync::Mutex;

use dyna_session_contracts::{
    METHOD_STAGE_API_TURN, METHOD_VERIFY_STAGED_TURN, TOPIC_CODEMODE_ADMISSION,
};
use serde_json::{Value, json};

use super::calls::complete_req;
use super::{FakeHost, TEST_POOL_SERVICE, call, edit, profile, seed};
use crate::host::block_on;
use crate::manifest::SERVICE;
use crate::route;

const SESSION: &str = "ses_1";

fn stage_req(host: &FakeHost, profile: &str, turn_id: &str, account_id: &str) -> Value {
    let resolved = call(host, "resolve", json!({ "name": profile })).unwrap();
    json!({
        "session_id": SESSION,
        "turn_id": turn_id,
        "binding": resolved["api_binding"],
        "account_id": account_id,
    })
}

fn staged_config(host: &FakeHost, profile: &str, turn_id: &str, account_id: &str) -> Value {
    call(
        host,
        METHOD_STAGE_API_TURN,
        stage_req(host, profile, turn_id, account_id),
    )
    .unwrap()["model_config"]
        .clone()
}

#[test]
fn the_transport_sees_a_on_every_step_until_the_next_turn_stages_b() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session(SESSION, "room_1", "sol");
    let a = staged_config(&host, "sol", "turn_a", "o1");
    assert_eq!(a["provider"], SERVICE);
    let mut req = complete_req(Some(SESSION));
    req["config"] = a.clone();
    req["config"]["max_tokens"] = json!(512);
    call(&host, "complete", req.clone()).unwrap();

    host.add_session(SESSION, "room_1", "opus");
    call(&host, "complete", req.clone()).unwrap();

    let b = staged_config(&host, "opus", "turn_b", "c1");
    assert_ne!(a["model"], b["model"]);
    let stale = call(&host, "complete", req.clone()).unwrap_err();
    assert_eq!(stale.code, "staged_turn_not_found");
    req["config"] = b;
    call(&host, "complete", req).unwrap();

    let sent = host.calls_to(TEST_POOL_SERVICE, "complete");
    assert_eq!(sent.len(), 3);
    for req in &sent[..2] {
        assert_account_a_config(&req["config"]);
    }
    let config = &sent[2]["config"];
    assert_eq!(config["provider"], "anthropic");
    assert_eq!(config["model"], "claude-opus-4-5");
    assert_eq!(config["account_id"], "c1");
}

fn assert_account_a_config(config: &Value) {
    assert_eq!(config["provider"], "openai");
    assert_eq!(config["model"], "gpt-5-codex");
    assert_eq!(config["account_id"], "o1");
    assert_eq!(config["reasoning_effort"], "high");
    assert_eq!(config["max_tokens"], 512);
    assert!(config["api_key"].is_null());
    assert!(config["base_url"].is_null());
}

#[test]
fn pre_turn_exposes_the_frozen_config_to_pool_and_restores_the_alias_for_the_loop() {
    let host = FakeHost::new();
    seed(&host);
    let alias = staged_config(&host, "sol", "turn_a", "o1");
    host.add_session(SESSION, "room_1", "opus");
    let input = json!({ "session_id": SESSION, "turn_id": 1, "model_config": alias });
    let pending = Mutex::default();
    let to_pool = block_on(route::on_pre_turn(&host, &pending, input)).unwrap();
    assert_eq!(to_pool["model_config"]["provider"], "openai");
    assert_eq!(to_pool["model_config"]["model"], "gpt-5-codex");
    assert_eq!(to_pool["model_config"]["reasoning_effort"], "high");
    assert_eq!(to_pool["model_config"]["account_id"], "o1");
    let to_loop = block_on(route::on_pre_turn(&host, &pending, to_pool)).unwrap();
    assert_eq!(to_loop["model_config"], alias);
}

#[test]
fn a_non_streaming_summary_uses_the_checkpoint_alias_and_pin() {
    let host = FakeHost::new();
    seed(&host);
    let alias = staged_config(&host, "sol", "turn_a", "o1");
    host.add_session(SESSION, "room_1", "opus");
    let mut req = complete_req(None);
    req["config"] = alias;
    req["config"]["max_tokens"] = json!(4096);
    req["config"]["reasoning_effort"] = Value::Null;
    call(&host, "complete", req).unwrap();
    let sent = host.calls_to(TEST_POOL_SERVICE, "complete").remove(0);
    assert_eq!(sent["config"]["provider"], "openai");
    assert_eq!(sent["config"]["model"], "gpt-5-codex");
    assert_eq!(sent["config"]["account_id"], "o1");
    assert_eq!(sent["config"]["max_tokens"], 4096);
    assert!(sent["stream_session_id"].is_null());
}

#[test]
fn an_admitted_codemode_turn_keeps_its_choice_but_a_new_account_turn_reads_the_toggle() {
    let mut host = FakeHost::new();
    host.codemode_tool = Some("code_exec");
    seed(&host);
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    sol["codemode_only"] = json!(true);
    edit(&host, json!({"action": "update", "profile": sol})).unwrap();
    let old = staged_config(&host, "sol", "turn_a", "o1");
    assert_eq!(host.emits_to(TOPIC_CODEMODE_ADMISSION).len(), 1);

    let mut summary = complete_req(None);
    summary["config"] = old.clone();
    call(&host, "complete", summary).unwrap();
    let mut req = complete_req(Some(SESSION));
    req["config"] = old.clone();
    req["tools"] = json!([
        {"name": "code_exec", "description": "JavaScript", "parameters": {}},
        {"name": "post", "description": "Message", "parameters": {}},
    ]);
    sol["codemode_only"] = json!(false);
    edit(&host, json!({"action": "update", "profile": sol})).unwrap();
    call(&host, "complete", req.clone()).unwrap();
    let next = staged_config(&host, "sol", "turn_b", "o2");
    assert_ne!(next["model"], old["model"]);
    req["config"] = next;
    call(&host, "complete", req.clone()).unwrap();

    let sent = host.calls_to(TEST_POOL_SERVICE, "complete");
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["tools"], json!([]));
    assert_eq!(sent[0]["config"]["account_id"], "o1");
    assert_eq!(sent[1]["tools"], json!([req["tools"][0]]));
    assert_eq!(sent[2]["tools"], req["tools"]);
    assert_eq!(sent[2]["config"]["account_id"], "o2");
    assert_eq!(host.emits_to(TOPIC_CODEMODE_ADMISSION).len(), 1);
}

#[test]
fn reserved_aliases_fail_closed_without_a_matching_session_turn_and_account() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session(SESSION, "room_1", "sol");
    host.add_session("other", "room_1", "opus");
    let alias = staged_config(&host, "sol", "turn_a", "o1");
    let mut req = complete_req(Some(SESSION));
    req["config"] = alias.clone();
    for (session, model, account, error) in [
        (
            None,
            alias["model"].clone(),
            Value::Null,
            "staged_turn_mismatch",
        ),
        (
            Some("other"),
            alias["model"].clone(),
            json!("o1"),
            "staged_turn_not_found",
        ),
        (
            Some(SESSION),
            json!("turn:unknown"),
            json!("o1"),
            "staged_turn_not_found",
        ),
        (
            Some(SESSION),
            alias["model"].clone(),
            json!("o2"),
            "staged_turn_mismatch",
        ),
        (
            Some(SESSION),
            alias["model"].clone(),
            Value::Null,
            "staged_turn_mismatch",
        ),
    ] {
        req["stream_session_id"] = json!(session);
        req["config"]["model"] = model;
        req["config"]["account_id"] = account;
        assert_eq!(
            call(&host, "complete", req.clone()).unwrap_err().code,
            error
        );
    }
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());
}

#[test]
fn storage_errors_cannot_return_or_route_a_staged_alias() {
    let mut host = FakeHost::new();
    seed(&host);
    let stage = stage_req(&host, "sol", "turn_a", "o1");
    host.storage_failure = Some("kv_put");
    assert_eq!(
        call(&host, METHOD_STAGE_API_TURN, stage).unwrap_err().code,
        "storage_failed"
    );
    host.storage_failure = None;
    let alias = staged_config(&host, "sol", "turn_a", "o1");
    host.storage_failure = Some("kv_get");
    let mut req = complete_req(Some(SESSION));
    req["config"] = alias;
    assert_eq!(
        call(&host, "complete", req).unwrap_err().code,
        "storage_failed"
    );
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());
}

#[test]
fn stage_requires_an_admitted_account_and_registered_api_provider() {
    let host = FakeHost::new();
    seed(&host);
    let mut req = stage_req(&host, "sol", "turn_a", "default");
    assert_eq!(
        call(&host, METHOD_STAGE_API_TURN, req.clone())
            .unwrap_err()
            .code,
        "missing_pinned_account"
    );
    req["account_id"] = json!("o1");
    req["binding"]["provider_id"] = json!("service.custom_unregistered");
    assert_eq!(
        call(&host, METHOD_STAGE_API_TURN, req).unwrap_err().code,
        "provider_not_found"
    );
}

#[test]
fn legacy_codemode_staged_turn_without_direct_tool_fails_closed_while_ordinary_turn_resumes() {
    let host = FakeHost::new();
    seed(&host);
    let alias = format!("turn:{SESSION}:legacy");
    host.kv.lock().unwrap().insert(
        (
            crate::manifest::NAMESPACE.to_owned(),
            format!("staged_api_turn:{SESSION}"),
        ),
        json!({
            "alias": alias,
            "binding": {
                "provider_id": "openai", "model": "gpt-5-codex",
                "reasoning_effort": "high", "codemode_only": true
            },
            "account_id": "o1", "target_service": TEST_POOL_SERVICE
        }),
    );
    let config = json!({
        "provider": SERVICE, "model": alias, "account_id": "o1", "max_tokens": 512,
    });
    let mut req = complete_req(Some(SESSION));
    req["config"] = config.clone();
    assert_eq!(call(&host, "complete", req).unwrap_err().code, "codemode_unavailable");
    let verify_err = |cfg: &Value| {
        call(&host, METHOD_VERIFY_STAGED_TURN, json!({ "session_id": SESSION, "model_config": cfg }))
            .unwrap_err()
            .code
    };
    assert_eq!(verify_err(&config), "codemode_unavailable");
    let pre = block_on(route::on_pre_turn(
        &host,
        &Mutex::default(),
        json!({ "session_id": SESSION, "turn_id": 1, "model_config": config }),
    ))
    .unwrap();
    assert!(pre["abort_reason"].as_str().unwrap_or_default().contains("codemode_unavailable"));
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());

    let ordinary = staged_config(&host, "sol", "turn_ord", "o1");
    call(&host, METHOD_VERIFY_STAGED_TURN, json!({ "session_id": SESSION, "model_config": ordinary })).unwrap();
    assert_eq!(verify_err(&config), "staged_turn_not_found");
    let mut ord_req = complete_req(Some(SESSION));
    ord_req["config"] = ordinary;
    ord_req["tools"] = json!([{"name": "post", "description": "Message", "parameters": {}}]);
    call(&host, "complete", ord_req.clone()).unwrap();
    let sent = host.calls_to(TEST_POOL_SERVICE, "complete");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["tools"], ord_req["tools"]);
}

#[test]
fn codemode_non_streaming_allows_zero_tool_compaction_and_rejects_tools_or_tool_calls() {
    let mut host = FakeHost::new();
    host.codemode_tool = Some("code_exec");
    seed(&host);
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    sol["codemode_only"] = json!(true);
    edit(&host, json!({"action": "update", "profile": sol})).unwrap();
    let alias = staged_config(&host, "sol", "turn_a", "o1");

    let mut summary = complete_req(None);
    summary["config"] = alias.clone();
    call(&host, "complete", summary.clone()).unwrap();
    assert_eq!(host.calls_to(TEST_POOL_SERVICE, "complete").len(), 1);

    *host.completion_tool_calls.lock().unwrap() = json!([
        {"id": "call_1", "name": "code_exec", "arguments": "{}"}
    ])
    .as_array()
    .unwrap()
    .clone();
    assert_eq!(
        call(&host, "complete", summary).unwrap_err().code,
        "tool_not_declared"
    );
    host.completion_tool_calls.lock().unwrap().clear();

    let before = host.calls_to(TEST_POOL_SERVICE, "complete").len();
    let mut with_tools = complete_req(None);
    with_tools["config"] = alias;
    with_tools["tools"] = json!([
        {"name": "code_exec", "description": "JavaScript", "parameters": {}},
    ]);
    assert_eq!(
        call(&host, "complete", with_tools).unwrap_err().code,
        "tool_not_declared"
    );
    assert_eq!(host.calls_to(TEST_POOL_SERVICE, "complete").len(), before);
}

#[test]
fn codemode_streaming_rejects_bad_declarations_and_undeclared_tool_call_batches() {
    let mut host = FakeHost::new();
    host.codemode_tool = Some("code_exec");
    seed(&host);
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    sol["codemode_only"] = json!(true);
    edit(&host, json!({"action": "update", "profile": sol})).unwrap();
    let alias = staged_config(&host, "sol", "turn_a", "o1");

    let mut req = complete_req(Some(SESSION));
    req["config"] = alias;
    req["tools"] = json!([
        {"name": "code_exec", "description": "JavaScript", "parameters": {}},
        {"name": "post", "description": "Message", "parameters": {}},
    ]);

    *host.tool_declarations_override.lock().unwrap() = Some(json!({
        "session_id": "ses_other",
        "tools": [{"name": "code_exec", "description": "JavaScript", "parameters": {}}],
        "boxed_tool": "code_exec",
    }));
    assert_eq!(
        call(&host, "complete", req.clone()).unwrap_err().code,
        "tool_unavailable"
    );

    *host.tool_declarations_override.lock().unwrap() = Some(json!({
        "session_id": SESSION,
        "tools": [{"name": "code_exec", "description": "JavaScript", "parameters": {}}],
        "boxed_tool": null,
    }));
    assert_eq!(
        call(&host, "complete", req.clone()).unwrap_err().code,
        "tool_unavailable"
    );

    *host.tool_declarations_override.lock().unwrap() = Some(json!({
        "session_id": SESSION,
        "tools": [
            {"name": "code_exec", "description": "JavaScript", "parameters": {}},
            {"name": "code_exec", "description": "Duplicate", "parameters": {}},
        ],
        "boxed_tool": "code_exec",
    }));
    assert_eq!(
        call(&host, "complete", req.clone()).unwrap_err().code,
        "tool_unavailable"
    );
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());

    *host.tool_declarations_override.lock().unwrap() = None;
    *host.completion_tool_calls.lock().unwrap() = json!([
        {"id": "call_1", "name": "code_exec", "arguments": "{}"},
        {"id": "call_2", "name": "post", "arguments": "{}"},
    ])
    .as_array()
    .unwrap()
    .clone();
    assert_eq!(
        call(&host, "complete", req).unwrap_err().code,
        "tool_not_declared"
    );
}

#[test]
fn unstaged_complete_and_link_complete_refuse_codemode_only_profiles() {
    let host = FakeHost::new();
    seed(&host);
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    sol["codemode_only"] = json!(true);
    edit(&host, json!({"action": "update", "profile": sol})).unwrap();
    host.add_session(SESSION, "room_1", "sol");

    let err = call(&host, "complete", complete_req(Some(SESSION))).unwrap_err();
    assert_eq!(err.code, "codemode_requires_staged_turn");

    let env = json!({
        "session_id": SESSION,
        "room_id": "room_1",
        "payload": complete_req(Some(SESSION)),
    });
    let link_err = call(&host, "link_complete", env).unwrap_err();
    assert_eq!(link_err.code, "codemode_requires_staged_turn");
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());
}

#[test]
fn stage_accepts_carried_direct_tool_without_reprobing_and_validates_combinations() {
    let mut host = FakeHost::new();
    seed(&host);
    let mut sol = profile("sol", "openai", "gpt-5-codex");
    sol["codemode_only"] = json!(true);
    edit(&host, json!({"action": "update", "profile": sol})).unwrap();

    let mut carried = stage_req(&host, "sol", "turn_carried", "o1");
    carried["direct_tool"] = json!("code_exec");
    let res = call(&host, METHOD_STAGE_API_TURN, carried).unwrap();
    assert_eq!(res["model_config"]["provider"], SERVICE);
    assert!(host.emits_to(TOPIC_CODEMODE_ADMISSION).is_empty());

    let mut empty_carried = stage_req(&host, "sol", "turn_empty", "o1");
    empty_carried["direct_tool"] = json!("   ");
    assert_eq!(
        call(&host, METHOD_STAGE_API_TURN, empty_carried)
            .unwrap_err()
            .code,
        "invalid_staged_turn"
    );

    let mut ordinary_with_tool = stage_req(&host, "opus", "turn_bad_ord", "c1");
    ordinary_with_tool["direct_tool"] = json!("code_exec");
    assert_eq!(
        call(&host, METHOD_STAGE_API_TURN, ordinary_with_tool)
            .unwrap_err()
            .code,
        "invalid_staged_turn"
    );

    let no_carried = stage_req(&host, "sol", "turn_probe_none", "o1");
    assert_eq!(
        call(&host, METHOD_STAGE_API_TURN, no_carried.clone())
            .unwrap_err()
            .code,
        "codemode_unavailable"
    );
    assert_eq!(host.emits_to(TOPIC_CODEMODE_ADMISSION).len(), 1);

    host.codemode_tool = Some("code_exec");
    host.codemode_admission_session = Some("ses_other");
    assert_eq!(
        call(&host, METHOD_STAGE_API_TURN, no_carried)
            .unwrap_err()
            .code,
        "codemode_unavailable"
    );
    assert_eq!(host.emits_to(TOPIC_CODEMODE_ADMISSION).len(), 2);
}
