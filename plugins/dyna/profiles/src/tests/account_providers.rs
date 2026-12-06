use dyna_accounts_contracts::{AccountProvider, ProviderCapability};
use nacho_contracts::ui::UiActionReq;
use serde_json::{Value, json};

use super::settings::{find, render, texts};
use super::{FakeHost, TEST_POOL_SERVICE, call, create, edit, profile};
use crate::host::block_on;
use crate::manifest::{ID, SERVICE};
use crate::settings::{self, ACTION_NEW, Ui};

fn provider(id: &str, name: &str, icon: &str, runtime_id: Option<&str>) -> AccountProvider {
    AccountProvider {
        id: id.to_owned(),
        name: name.to_owned(),
        icon: icon.to_owned(),
        service: "mock.agent_cli".to_owned(),
        runtime_id: runtime_id.map(str::to_owned),
        auth_kind: dyna_accounts_contracts::AuthKind::SignIn,
        capabilities: vec![ProviderCapability::Preferred],
    }
}

fn complete_req(session: &str) -> Value {
    json!({
        "config": { "provider": SERVICE, "model": "ignored", "max_tokens": 512 },
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [],
        "stream_session_id": session,
    })
}

fn seed_dynamic_providers(host: &FakeHost) {
    host.set_account_providers(vec![
        provider("anthropic", "Claude", "sparkles", None),
        provider("antigravity", "Antigravity", "orbit", Some("agent-cli")),
    ]);
}

#[test]
fn dynamic_provider_validation_accepts_registered_runtime_provider_and_rejects_unknown() {
    let host = FakeHost::new();
    seed_dynamic_providers(&host);

    let created = edit(
        &host,
        json!({
            "action": "create",
            "profile": profile("neon", "antigravity", "gemini-4-neon"),
        }),
    )
    .unwrap();
    assert_eq!(created["profile"]["provider"], "antigravity");

    let refused = edit(
        &host,
        json!({
            "action": "create",
            "profile": profile("bad", "unregistered", "some-model"),
        }),
    )
    .unwrap_err();
    assert_eq!(refused.code, "invalid_profile");
}

#[test]
fn resolve_returns_runtime_id_for_runtime_provider_and_omits_it_for_pool_provider() {
    let host = FakeHost::new();
    seed_dynamic_providers(&host);
    create(&host, profile("neon", "antigravity", "gemini-4-neon"));
    create(&host, profile("opus", "anthropic", "claude-opus-4-5"));

    let neon = call(&host, "resolve", json!({ "name": "neon" })).unwrap();
    assert_eq!(neon["runtime_id"], "agent-cli");
    assert!(neon.get("api_binding").is_none());

    let opus = call(&host, "resolve", json!({ "name": "opus" })).unwrap();
    assert!(opus.get("runtime_id").is_none());
    assert_eq!(opus["api_binding"]["provider_id"], "anthropic");
}

#[test]
fn resolve_carries_the_cli_request_only_for_opted_in_capable_providers() {
    let host = FakeHost::new();
    let mut capable = provider("antigravity", "Antigravity", "orbit", Some("agent-cli"));
    capable
        .capabilities
        .push(ProviderCapability::CliCodemodeOnly);
    host.set_account_providers(vec![
        capable,
        provider("claude", "Claude", "sparkles", Some("agent-cli")),
    ]);
    create(&host, profile("default-cli", "antigravity", "mock"));
    for (name, provider) in [("narrow-cli", "antigravity"), ("other-cli", "claude")] {
        let mut data = profile(name, provider, "mock");
        data["codemode_only"] = json!(true);
        create(&host, data);
    }
    for (name, expected) in [("default-cli", false), ("narrow-cli", true)] {
        let resolved = call(&host, "resolve", json!({ "name": name })).unwrap();
        assert_eq!(resolved["acp_codemode_only"], expected);
        assert!(resolved.get("api_binding").is_none());
    }
    let err = call(&host, "resolve", json!({ "name": "other-cli" })).unwrap_err();
    assert_eq!(err.code, "codemode_unsupported_provider");
}

#[test]
fn complete_refuses_runtime_backed_profile_without_calling_pool() {
    let host = FakeHost::new();
    seed_dynamic_providers(&host);
    create(&host, profile("neon", "antigravity", "gemini-4-neon"));
    host.add_session("ses_1", "room_1", "neon");

    let err = call(&host, "complete", complete_req("ses_1")).unwrap_err();
    assert_eq!(err.code, "runtime_profile");
    assert!(err.message.contains("agent-cli"), "{}", err.message);
    assert!(host.calls_to(TEST_POOL_SERVICE, "complete").is_empty());
}

#[test]
fn settings_editor_picker_lists_dynamic_account_providers() {
    let host = FakeHost::new();
    seed_dynamic_providers(&host);
    create(&host, profile("neon", "antigravity", "gemini-4-neon"));
    let ui = Ui::default();
    let req = UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        action_id: ACTION_NEW.to_owned(),
        payload: json!({}),
    };
    assert!(block_on(settings::handle_action(&host, &ui, req)).ok);
    let g = ui.get().editor.unwrap().generation;
    let root = render(&host, &ui);
    let picker = find(&root, "id", &format!("profile-provider-{g}")).unwrap();
    let labels: Vec<&str> = picker["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["Claude", "Antigravity"]);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Antigravity · gemini-4-neon")
    );
}
