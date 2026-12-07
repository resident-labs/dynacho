use serde_json::{Value, json};

use crate::{
    AccountAction, AccountItem, AccountOutcome, AccountProvider, AccountState, AccountSwitchEvent,
    AcquireAccountReq, AcquireAccountRes, AuthKind, BalanceState, PendingSignIn,
    ProviderCapability, QuotaReading, QuotaWindow, RegisterProviderReq, ReportOutcomeReq,
    ReportOutcomeRes, SignInPendingRes, SignInStep, StartAvailability, StartAvailabilityRequest,
    WindowStatus,
};

#[test]
fn account_provider_round_trips_with_and_without_runtime_id() {
    let pool = AccountProvider {
        id: "anthropic".to_owned(),
        name: "Claude".to_owned(),
        icon: "sparkles".to_owned(),
        service: "service.dyna_model_pool".to_owned(),
        runtime_id: None,
        auth_kind: AuthKind::SignIn,
        capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
    };
    let pool_json = serde_json::to_value(&pool).unwrap();
    assert!(pool_json.get("runtime_id").is_none());
    assert_eq!(pool_json["auth_kind"], json!("sign_in"));
    assert_eq!(
        serde_json::from_value::<AccountProvider>(pool_json).unwrap(),
        pool
    );

    let legacy_json = json!({
        "id": "anthropic",
        "name": "Claude",
        "icon": "sparkles",
        "service": "service.dyna_model_pool",
        "capabilities": ["usage", "preferred"],
    });
    assert_eq!(
        serde_json::from_value::<AccountProvider>(legacy_json).unwrap(),
        pool
    );

    let cli = AccountProvider {
        id: "antigravity".to_owned(),
        name: "Antigravity".to_owned(),
        icon: "terminal".to_owned(),
        service: "service.dyna_agent_cli".to_owned(),
        runtime_id: Some("agent-cli".to_owned()),
        auth_kind: AuthKind::SignIn,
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
fn pending_signin_res_round_trips() {
    let pending = SignInPendingRes {
        pending: Some(PendingSignIn {
            attempt_id: "att-1".to_owned(),
            provider_id: "opencode-go".to_owned(),
            reconnect_account_id: Some("acc-go".to_owned()),
            step: SignInStep::ApiKey {
                instructions: "Paste key".to_owned(),
                placeholder: "sk-...".to_owned(),
                label_placeholder: "Optional label".to_owned(),
            },
        }),
    };
    let encoded = serde_json::to_string(&pending).unwrap();
    let decoded: SignInPendingRes = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, pending);
}

#[test]
fn registration_and_acquire_contracts_round_trip() {
    let reg = RegisterProviderReq {
        plugin_id: "dyna.model-pool".to_owned(),
        provider: AccountProvider {
            id: "opencode-go".to_owned(),
            name: "OpenCode Go".to_owned(),
            icon: "key-round".to_owned(),
            service: "service.dyna_model_pool".to_owned(),
            runtime_id: None,
            auth_kind: AuthKind::ApiKey,
            capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
        },
    };
    let encoded = serde_json::to_value(&reg).unwrap();
    assert_eq!(encoded["provider"]["auth_kind"], json!("api_key"));
    assert_eq!(
        serde_json::from_value::<RegisterProviderReq>(encoded).unwrap(),
        reg
    );

    let acq = AcquireAccountReq {
        provider_id: "anthropic".to_owned(),
        model: "claude-sonnet-4".to_owned(),
        session_id: Some("ses-1".to_owned()),
        continuing: true,
        previous_account_id: None,
        requested_account_id: None,
        tried: vec!["acc-1".to_owned()],
    };
    assert_eq!(
        serde_json::from_value::<AcquireAccountReq>(serde_json::to_value(&acq).unwrap()).unwrap(),
        acq
    );

    let res = AcquireAccountRes::Unavailable {
        code: "quota_spent".to_owned(),
        message: "all spent".to_owned(),
        retry_after_ms: Some(60_000),
    };
    let res_json = serde_json::to_value(&res).unwrap();
    assert_eq!(res_json["kind"], json!("unavailable"));
    assert_eq!(
        serde_json::from_value::<AcquireAccountRes>(res_json).unwrap(),
        res
    );
}

#[test]
fn outcome_switch_and_reading_contracts_round_trip() {
    let outcome = ReportOutcomeReq {
        provider_id: "antigravity".to_owned(),
        account_id: "acc-agy".to_owned(),
        model: "gemini".to_owned(),
        session_id: Some("ses-2".to_owned()),
        loop_turn_id: Some(2),
        continuing: true,
        outcome: AccountOutcome::Quarantine {
            permanent: true,
            reason: "403 restricted".to_owned(),
            allow_switch: false,
        },
    };
    let out_json = serde_json::to_value(&outcome).unwrap();
    assert_eq!(out_json["outcome"]["kind"], json!("quarantine"));
    assert_eq!(
        serde_json::from_value::<ReportOutcomeReq>(out_json).unwrap(),
        outcome
    );

    let switch_res = ReportOutcomeRes::Switch {
        from_account_id: "acc-1".to_owned(),
    };
    assert_eq!(
        serde_json::from_value::<ReportOutcomeRes>(serde_json::to_value(&switch_res).unwrap())
            .unwrap(),
        switch_res
    );

    let evt = AccountSwitchEvent {
        session_id: "ses-1".to_owned(),
        provider_id: "anthropic".to_owned(),
        from_account_id: "acc-1".to_owned(),
        loop_turn_id: Some(2),
    };
    assert_eq!(
        serde_json::from_value::<AccountSwitchEvent>(serde_json::to_value(&evt).unwrap()).unwrap(),
        evt
    );

    let reading = QuotaReading {
        observed_at: 1_700_000_000,
        windows: vec![QuotaWindow {
            model: None,
            window_secs: 604_800,
            used_percent: 25.0,
            reset_at: Some(1_700_500_000),
        }],
        balance: BalanceState::Subscription,
    };
    assert_eq!(
        serde_json::from_value::<QuotaReading>(serde_json::to_value(&reading).unwrap()).unwrap(),
        reading
    );
}

#[test]
fn start_availability_contracts_round_trip() {
    let req = StartAvailabilityRequest {
        provider_id: "anthropic".to_owned(),
        model: "claude-sonnet-4".to_owned(),
        session_id: "ses-1".to_owned(),
        previous_account_id: Some("acc-2".to_owned()),
        requested_account_id: Some("acc-1".to_owned()),
        continuing: true,
        excluded_account_id: None,
    };
    let encoded = serde_json::to_value(&req).unwrap();
    assert!(encoded.get("excluded_account_id").is_none());
    assert_eq!(encoded["continuing"], json!(true));
    assert_eq!(
        serde_json::from_value::<StartAvailabilityRequest>(serde_json::to_value(&req).unwrap())
            .unwrap(),
        req
    );

    let deferred = StartAvailability::TimedQuota {
        retry_at_ms: 1_700_000_000_000,
    };
    let encoded = serde_json::to_value(deferred).unwrap();
    assert_eq!(
        encoded,
        json!({ "kind": "timed_quota", "retry_at_ms": 1_700_000_000_000_i64 })
    );
    assert_eq!(
        serde_json::from_value::<StartAvailability>(encoded).unwrap(),
        deferred
    );
    assert_eq!(
        serde_json::to_value(StartAvailability::NotDeferred).unwrap(),
        json!({ "kind": "not_deferred" })
    );
}
