use dyna_accounts_contracts::{AccountProvider, AuthKind, ProviderCapability};
use dyna_session_contracts::{METHOD_STAGE_API_TURN, METHOD_VERIFY_STAGED_TURN};
use serde_json::{Value, json};

use super::{FakeHost, TEST_POOL_SERVICE, call, profile};
use crate::manifest::{NAMESPACE, SERVICE};

fn provider(
    id: &str,
    runtime_id: Option<&str>,
    capabilities: Vec<ProviderCapability>,
) -> AccountProvider {
    AccountProvider {
        id: id.to_owned(),
        name: id.to_owned(),
        icon: "sparkles".to_owned(),
        service: if runtime_id.is_some() {
            "mock.agent_cli".to_owned()
        } else {
            TEST_POOL_SERVICE.to_owned()
        },
        runtime_id: runtime_id.map(str::to_owned),
        auth_kind: AuthKind::SignIn,
        capabilities,
    }
}

fn seed_legacy_kv(host: &FakeHost, name: &str, provider_id: &str, codemode_only: bool) {
    let mut value = profile(name, provider_id, "mock-model");
    if codemode_only {
        value["codemode_only"] = json!(true);
    }
    host.kv
        .lock()
        .unwrap()
        .insert((NAMESPACE.to_owned(), format!("profile:{name}")), value);
}

fn mixed_providers() -> Vec<AccountProvider> {
    vec![
        provider("anthropic", None, vec![ProviderCapability::Usage]),
        provider("openai", None, vec![ProviderCapability::Usage]),
        provider(
            "antigravity",
            Some("agent-cli"),
            vec![ProviderCapability::Preferred, ProviderCapability::CliCodemodeOnly],
        ),
        provider("claude", Some("agent-cli"), vec![ProviderCapability::Preferred]),
    ]
}

#[test]
fn rollout_switches_supported_reports_statuses_and_second_run_is_noop() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "native-old", "anthropic", false);
    seed_legacy_kv(&host, "acp-capable", "antigravity", false);
    seed_legacy_kv(&host, "acp-unsupported", "claude", false);
    seed_legacy_kv(&host, "missing-provider", "unregistered", false);
    seed_legacy_kv(&host, "already-on", "openai", true);

    let before = call(&host, "get", json!({ "name": "native-old" })).unwrap();
    assert!(!before["profile"]["codemode_only"].as_bool().unwrap_or(false));

    let first = call(&host, "rollout_codemode_only", json!({})).unwrap();
    assert_eq!(
        first["profiles"],
        json!([
            { "name": "acp-capable", "provider": "antigravity", "status": "switched" },
            {
                "name": "acp-unsupported",
                "provider": "claude",
                "status": "unsupported",
                "reason": "Provider 'claude' does not support codemode-only mode."
            },
            { "name": "already-on", "provider": "openai", "status": "already_on" },
            {
                "name": "missing-provider",
                "provider": "unregistered",
                "status": "unsupported",
                "reason": "Provider 'unregistered' is not registered."
            },
            { "name": "native-old", "provider": "anthropic", "status": "switched" }
        ])
    );

    let writes_before = host
        .calls_to(nacho_contracts::services::STORAGE, "kv_put")
        .len();
    let second = call(&host, "rollout_codemode_only", json!({})).unwrap();
    let writes_after = host
        .calls_to(nacho_contracts::services::STORAGE, "kv_put")
        .len();
    assert_eq!(writes_before, writes_after);
    assert_eq!(
        second["profiles"],
        json!([
            { "name": "acp-capable", "provider": "antigravity", "status": "already_on" },
            {
                "name": "acp-unsupported",
                "provider": "claude",
                "status": "unsupported",
                "reason": "Provider 'claude' does not support codemode-only mode."
            },
            { "name": "already-on", "provider": "openai", "status": "already_on" },
            {
                "name": "missing-provider",
                "provider": "unregistered",
                "status": "unsupported",
                "reason": "Provider 'unregistered' is not registered."
            },
            { "name": "native-old", "provider": "anthropic", "status": "already_on" }
        ])
    );
}

#[test]
fn new_profiles_default_to_codemode_only_on_supported_and_false_on_unsupported() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    host.add_session("ses_root", "room_1", "");

    let native = call(
        &host,
        "create",
        json!({ "profile": profile("new-native", "anthropic", "claude-opus-4-5") }),
    )
    .unwrap();
    assert_eq!(native["profile"]["codemode_only"], true);

    let acp = call(
        &host,
        "create",
        json!({ "profile": profile("new-agy", "antigravity", "gemini-3-pro") }),
    )
    .unwrap();
    assert_eq!(acp["profile"]["codemode_only"], true);

    let unsupported = call(
        &host,
        "create",
        json!({ "profile": profile("new-claude", "claude", "claude-3") }),
    )
    .unwrap();
    assert!(!unsupported["profile"]["codemode_only"].as_bool().unwrap_or(false));

    let mut explicit_off = profile("opt-off", "anthropic", "claude-opus-4-5");
    explicit_off["codemode_only"] = json!(false);
    let tool_res = call(
        &host,
        "invoke_tool",
        json!({
            "session_id": "ses_root",
            "tool_name": "profile",
            "arguments": { "action": "create", "profile": explicit_off }
        }),
    )
    .unwrap();
    assert_eq!(tool_res["ok"], true, "{tool_res}");
    let got_off = call(&host, "get", json!({ "name": "opt-off" })).unwrap();
    assert!(!got_off["profile"]["codemode_only"].as_bool().unwrap_or(false));

    let tool_default = call(
        &host,
        "invoke_tool",
        json!({
            "session_id": "ses_root",
            "tool_name": "profile",
            "arguments": { "action": "create", "profile": profile("tool-native", "openai", "gpt-5") }
        }),
    )
    .unwrap();
    assert_eq!(tool_default["ok"], true, "{tool_default}");
    let got_default = call(&host, "get", json!({ "name": "tool-native" })).unwrap();
    assert_eq!(got_default["profile"]["codemode_only"], true);

    let mut explicit_bad = profile("bad-claude", "claude", "claude-3");
    explicit_bad["codemode_only"] = json!(true);
    call(&host, "create", json!({ "profile": explicit_bad })).unwrap();
    let err = call(&host, "resolve", json!({ "name": "bad-claude" })).unwrap_err();
    assert_eq!(err.code, "codemode_unsupported_provider");
}

fn complete_and_tool_names(host: &FakeHost, config: &Value, index: usize) -> Vec<String> {
    call(
        host,
        "complete",
        json!({
            "config": config,
            "messages": [{ "role": "user", "content": "step" }],
            "tools": [
                { "name": "read_file", "description": "read", "parameters": {} },
                { "name": "code_exec", "description": "code", "parameters": {} }
            ],
            "stream_session_id": "ses_parked",
        }),
    )
    .unwrap();
    host.calls_to(TEST_POOL_SERVICE, "complete")[index]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn rollout_preserves_parked_ordinary_turn_and_narrows_next_admitted_turn() {
    let mut host = FakeHost::new();
    host.codemode_tool = Some("code_exec");
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "parked-native", "anthropic", false);

    let parked_stage: Value = call(
        &host,
        METHOD_STAGE_API_TURN,
        json!({
            "session_id": "ses_parked",
            "turn_id": "turn_1",
            "account_id": "acc_1",
            "binding": {
                "provider_id": "anthropic",
                "model": "mock-model",
                "codemode_only": false
            }
        }),
    )
    .unwrap();
    let parked_config = parked_stage["model_config"].clone();

    let report = call(&host, "rollout_codemode_only", json!({})).unwrap();
    assert_eq!(report["profiles"][0]["status"], "switched");

    call(
        &host,
        METHOD_VERIFY_STAGED_TURN,
        json!({ "session_id": "ses_parked", "model_config": parked_config }),
    )
    .unwrap();
    assert_eq!(
        complete_and_tool_names(&host, &parked_config, 0),
        vec!["read_file", "code_exec"]
    );

    let resolved = call(&host, "resolve", json!({ "name": "parked-native" })).unwrap();
    assert_eq!(resolved["model_config"]["provider"], SERVICE);
    assert_eq!(resolved["api_binding"]["codemode_only"], true);

    let next_stage: Value = call(
        &host,
        METHOD_STAGE_API_TURN,
        json!({
            "session_id": "ses_parked",
            "turn_id": "turn_2",
            "account_id": "acc_1",
            "binding": resolved["api_binding"],
        }),
    )
    .unwrap();
    assert_eq!(
        complete_and_tool_names(&host, &next_stage["model_config"], 1),
        vec!["code_exec"]
    );
}
