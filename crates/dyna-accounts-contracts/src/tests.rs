use serde_json::{Value, json};

use crate::{
    AccountAction, AccountItem, AccountProvider, AccountState, AccountsSnapshot, PendingSignIn,
    ProviderCapability, SignInStep, WindowStatus,
};

#[test]
fn account_provider_round_trips_with_and_without_runtime_id() {
    let pool = AccountProvider {
        id: "anthropic".to_owned(),
        name: "Claude".to_owned(),
        icon: "sparkles".to_owned(),
        service: "service.dyna_model_pool".to_owned(),
        runtime_id: None,
        capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
    };
    let pool_json = serde_json::to_value(&pool).unwrap();
    assert!(pool_json.get("runtime_id").is_none());
    assert_eq!(
        serde_json::from_value::<AccountProvider>(pool_json).unwrap(),
        pool
    );

    let cli = AccountProvider {
        id: "antigravity".to_owned(),
        name: "Antigravity".to_owned(),
        icon: "terminal".to_owned(),
        service: "service.dyna_agent_cli".to_owned(),
        runtime_id: Some("agent-cli".to_owned()),
        capabilities: vec![ProviderCapability::Serves],
    };
    let cli_json = serde_json::to_value(&cli).unwrap();
    assert_eq!(cli_json["runtime_id"], json!("agent-cli"));
    assert_eq!(
        serde_json::from_value::<AccountProvider>(cli_json).unwrap(),
        cli
    );
}

#[test]
fn account_item_round_trips_with_usage_some_and_none() {
    let with_usage = AccountItem {
        id: "acc-1".to_owned(),
        provider_id: "anthropic".to_owned(),
        label: "Claude 1".to_owned(),
        identity: "aria@example.com".to_owned(),
        state: AccountState::Quarantined,
        state_detail: Some("Paused after Claude refused it. Reconnect to resume.".to_owned()),
        preferred: Some(true),
        serves: None,
        actions: vec![AccountAction::Remove, AccountAction::Reconnect],
        usage: Some(vec![WindowStatus {
            name: "weekly".to_owned(),
            model: None,
            used_percent: 42.5,
            elapsed_percent: Some(50.0),
            reset_at: Some(1_700_000_000),
        }]),
    };
    let encoded = serde_json::to_value(&with_usage).unwrap();
    assert_eq!(encoded["state"], json!("quarantined"));
    assert_eq!(encoded["actions"], json!(["remove", "reconnect"]));
    assert!(encoded.get("serves").is_none());
    assert_eq!(
        serde_json::from_value::<AccountItem>(encoded).unwrap(),
        with_usage
    );

    let without_usage = AccountItem {
        id: "acc-2".to_owned(),
        provider_id: "antigravity".to_owned(),
        label: "Antigravity 1".to_owned(),
        identity: "aria@example.com".to_owned(),
        state: AccountState::Active,
        state_detail: Some("limit reached, resumes 14:00".to_owned()),
        preferred: None,
        serves: Some(vec!["neon".to_owned()]),
        actions: vec![AccountAction::Remove, AccountAction::ClearLimit],
        usage: None,
    };
    let encoded = serde_json::to_value(&without_usage).unwrap();
    assert!(encoded.get("usage").is_none());
    assert!(encoded.get("preferred").is_none());
    assert_eq!(encoded["actions"], json!(["remove", "clear_limit"]));
    assert_eq!(
        serde_json::from_value::<AccountItem>(encoded).unwrap(),
        without_usage
    );
}

#[test]
fn signin_step_variants_serialize_with_expected_kind_tags() {
    let steps = [
        (
            "oauth_link",
            SignInStep::OAuthLink {
                auth_url: "https://auth.example/start".to_owned(),
                instructions: "Open link".to_owned(),
                placeholder: "Paste code".to_owned(),
            },
        ),
        (
            "api_key",
            SignInStep::ApiKey {
                instructions: "Paste key".to_owned(),
                placeholder: "sk-...".to_owned(),
                label_placeholder: "Optional label".to_owned(),
            },
        ),
        (
            "browser_poll",
            SignInStep::BrowserPoll {
                auth_url: "https://auth.example/poll".to_owned(),
                instructions: "Finish in browser".to_owned(),
            },
        ),
        (
            "installing",
            SignInStep::Installing {
                title: "Installing Antigravity CLI…".to_owned(),
                status: "Downloading binary…".to_owned(),
                error: None,
            },
        ),
        (
            "installing",
            SignInStep::Installing {
                title: "Installing Mistral Vibe CLI…".to_owned(),
                status: "Starting installer…".to_owned(),
                error: Some("curl failed with exit code 22".to_owned()),
            },
        ),
    ];
    for (expected_kind, step) in steps {
        let encoded: Value = serde_json::to_value(&step).unwrap();
        assert_eq!(encoded["kind"], json!(expected_kind));
        if matches!(step, SignInStep::Installing { error: None, .. }) {
            assert!(encoded.get("error").is_none());
        }
        assert_eq!(serde_json::from_value::<SignInStep>(encoded).unwrap(), step);
    }
}

#[test]
fn accounts_snapshot_round_trips_with_pending_signin_and_error() {
    let snapshot = AccountsSnapshot {
        providers: vec![AccountProvider {
            id: "opencode-go".to_owned(),
            name: "OpenCode Go".to_owned(),
            icon: "key-round".to_owned(),
            service: "service.dyna_model_pool".to_owned(),
            runtime_id: None,
            capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
        }],
        accounts: vec![AccountItem {
            id: "acc-go".to_owned(),
            provider_id: "opencode-go".to_owned(),
            label: "Go 1".to_owned(),
            identity: "deadbeef01234567".to_owned(),
            state: AccountState::SignInExpired,
            state_detail: Some("Sign-in expired".to_owned()),
            preferred: Some(false),
            serves: None,
            actions: vec![AccountAction::Remove, AccountAction::Reconnect],
            usage: Some(Vec::new()),
        }],
        pending_signin: Some(PendingSignIn {
            attempt_id: "att-1".to_owned(),
            provider_id: "opencode-go".to_owned(),
            reconnect_account_id: Some("acc-go".to_owned()),
            step: SignInStep::ApiKey {
                instructions: "Paste key".to_owned(),
                placeholder: "sk-...".to_owned(),
                label_placeholder: "Optional label".to_owned(),
            },
        }),
        error: Some("bad key".to_owned()),
    };
    let encoded = serde_json::to_string(&snapshot).unwrap();
    let decoded: AccountsSnapshot = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, snapshot);
}
