use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountProvider, AuthKind, ProviderCapability, REGISTER_PROVIDER,
    RegisterProviderReq,
};
use nacho_contracts::services;
use nacho_kernel::Payload;
use serde_json::{Value, json};

use crate::boot::DynachoHost;
use crate::config::{HostFileConfig, ResolvedConfig, ServeArgs};

async fn call_svc(host: &DynachoHost, svc: &str, method: &str, body: Value) -> Value {
    let payload = host
        .kernel
        .call_service(svc, method, Payload::json(&body).unwrap())
        .await
        .unwrap_or_else(|err| panic!("{svc}/{method}: {err}"));
    if payload.body.is_empty() {
        Value::Null
    } else {
        payload.parse_json().unwrap()
    }
}

async fn seed_legacy_profile(
    host: &DynachoHost,
    name: &str,
    provider: &str,
    model: &str,
    codemode_only: bool,
) {
    let mut value = json!({
        "name": name,
        "provider": provider,
        "model": model,
        "description": "legacy pre-rollout profile"
    });
    if codemode_only {
        value["codemode_only"] = json!(true);
    }
    call_svc(
        host,
        services::STORAGE,
        "kv_put",
        json!({
            "namespace": "dyna_profiles",
            "key": format!("profile:{name}"),
            "value": value
        }),
    )
    .await;
}

fn resolved_config(dir: &std::path::Path) -> ResolvedConfig {
    let mut file = HostFileConfig::default();
    file.plugins.connect.no_tunnel = true;
    file.plugins.agent_cli.bind_addr = Some("127.0.0.1:0".to_owned());
    let args = ServeArgs {
        data_dir: Some(dir.to_path_buf()),
        ..ServeArgs::default()
    };
    ResolvedConfig::resolve(&args, file, None).unwrap()
}

async fn register_unsupported_cli_provider(host: &DynachoHost) {
    let req = RegisterProviderReq {
        plugin_id: "test.unsupported-cli".to_owned(),
        provider: AccountProvider {
            id: "legacy-cli".to_owned(),
            name: "Legacy CLI".to_owned(),
            icon: "terminal".to_owned(),
            service: dyna_acp_providers::SERVICE.to_owned(),
            runtime_id: Some(dyna_acp_providers::RUNTIME_ID.to_owned()),
            auth_kind: AuthKind::SignIn,
            capabilities: vec![ProviderCapability::Preferred],
        },
    };
    call_svc(
        host,
        ACCOUNTS_SERVICE,
        REGISTER_PROVIDER,
        serde_json::to_value(&req).unwrap(),
    )
    .await;
}

async fn assert_new_profile_defaults(host: &DynachoHost) {
    for (name, provider, model, expected) in [
        ("new-native", "openai", "gpt-5", true),
        ("new-agy", "antigravity", "gemini-3-pro", true),
        ("new-claude", "claude-code", "claude-sonnet-4-6", true),
        ("new-unsupported", "legacy-cli", "legacy-1", false),
    ] {
        let created = call_svc(
            host,
            dyna_profiles::SERVICE,
            "create",
            json!({ "profile": { "name": name, "provider": provider, "model": model } }),
        )
        .await;
        assert_eq!(
            created["profile"]["codemode_only"].as_bool().unwrap_or(false),
            expected,
            "{name}: {created}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_does_not_silently_flip_and_explicit_rollout_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = resolved_config(dir.path());

    let host1 = DynachoHost::boot(&cfg).await.unwrap();
    seed_legacy_profile(&host1, "legacy-native", "openai", "gpt-5", false).await;
    seed_legacy_profile(&host1, "legacy-agy", "antigravity", "gemini-3-pro", false).await;
    seed_legacy_profile(&host1, "legacy-claude", "claude-code", "claude-sonnet-4-6", false).await;
    seed_legacy_profile(&host1, "legacy-unsupported", "legacy-cli", "legacy-1", false).await;
    seed_legacy_profile(&host1, "legacy-on", "opencode-go", "glm-5", true).await;
    host1.shutdown().await;

    let host2 = DynachoHost::boot(&cfg).await.unwrap();
    register_unsupported_cli_provider(&host2).await;
    let before = call_svc(&host2, dyna_profiles::SERVICE, "list", json!({})).await;
    let flag = |list: &Value, name: &str| {
        list["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap()["codemode_only"]
            .as_bool()
            .unwrap_or(false)
    };
    assert!(!flag(&before, "legacy-native"));
    assert!(!flag(&before, "legacy-agy"));
    assert!(!flag(&before, "legacy-claude"));
    assert!(!flag(&before, "legacy-unsupported"));
    assert!(flag(&before, "legacy-on"));

    let first = call_svc(&host2, dyna_profiles::SERVICE, "rollout_codemode_only", json!({})).await;
    assert_eq!(
        first["profiles"],
        json!([
            { "name": "legacy-agy", "provider": "antigravity", "status": "switched" },
            { "name": "legacy-claude", "provider": "claude-code", "status": "switched" },
            { "name": "legacy-native", "provider": "openai", "status": "switched" },
            { "name": "legacy-on", "provider": "opencode-go", "status": "already_on" },
            { "name": "legacy-unsupported", "provider": "legacy-cli", "status": "unsupported", "reason": "Provider 'legacy-cli' does not support codemode-only mode." }
        ])
    );

    let second = call_svc(&host2, dyna_profiles::SERVICE, "rollout_codemode_only", json!({})).await;
    assert_eq!(
        second["profiles"],
        json!([
            { "name": "legacy-agy", "provider": "antigravity", "status": "already_on" },
            { "name": "legacy-claude", "provider": "claude-code", "status": "already_on" },
            { "name": "legacy-native", "provider": "openai", "status": "already_on" },
            { "name": "legacy-on", "provider": "opencode-go", "status": "already_on" },
            { "name": "legacy-unsupported", "provider": "legacy-cli", "status": "unsupported", "reason": "Provider 'legacy-cli' does not support codemode-only mode." }
        ])
    );

    assert_new_profile_defaults(&host2).await;
    host2.shutdown().await;
}
