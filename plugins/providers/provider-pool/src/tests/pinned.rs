use std::time::{SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{AccountProvider, AuthKind, ProviderCapability, RoutingAccountView};
use nacho_contracts::agent::{LoopCheckpoint, LoopPhase};

use super::*;

fn pinned_state(prior: Option<(&str, &str)>) -> FakeAccountsState {
    let mut state = FakeAccountsState {
        accounts: vec![account("acct-1", "cli"), account("acct-2", "cli")],
        providers: ListAccountProvidersRes {
            providers: vec![AccountProvider {
                id: "cli".to_owned(),
                name: "CLI".to_owned(),
                icon: String::new(),
                service: "test.cli".to_owned(),
                runtime_id: None,
                auth_kind: AuthKind::SignIn,
                capabilities: vec![ProviderCapability::QuotaHandoff],
            }],
        },
        ..Default::default()
    };
    state.routing.accounts.push(eligible("acct-2"));
    if let Some((provider, id)) = prior {
        let mut config = pre_turn("s1", 1, provider).model_config;
        config.account_id = Some(id.to_owned());
        state.checkpoint = Some(
            serde_json::to_value(LoopCheckpoint {
                session_id: "s1".to_owned(),
                turn_id: 1,
                step: 0,
                max_steps: 10,
                phase: LoopPhase::Idle,
                messages: Vec::new(),
                drop_on_compaction_indices: Vec::new(),
                model_config: config,
                supports_vision: None,
                context_window: None,
                prompt_usage: None,
                external_service: None,
            })
            .unwrap(),
        );
    }
    state
}

fn eligible(id: &str) -> RoutingAccountView {
    RoutingAccountView {
        account_id: id.to_owned(),
        state: "eligible".to_owned(),
        rank: Some(1),
        deadline: None,
        reason: None,
    }
}

async fn admit(kernel: &Kernel, explicit: Option<&str>) -> PreTurnPayload {
    let mut request = pre_turn("s1", 2, "cli");
    request.model_config.account_id = explicit.map(str::to_owned);
    kernel
        .emit(topics::AGENT_PRE_TURN, Payload::json(&request).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn persisted_same_provider_pin_used_when_no_account_was_requested() {
    let mut fixture = pinned_state(Some(("cli", "acct-1")));
    fixture.routing.accounts.push(eligible("acct-1"));
    let state = Arc::new(Mutex::new(fixture));
    let kernel = setup(Arc::clone(&state)).await;
    let result = admit(&kernel, None).await;
    assert_eq!(result.model_config.account_id.as_deref(), Some("acct-1"));
    assert_eq!(result.abort_reason, None);
    assert!(state.lock().unwrap().acquire_calls.is_empty());

    emit_done_error(
        &kernel,
        "s1",
        2,
        "Quota reached (retry_after_secs=363240)",
        "rate_limited",
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.report_calls.len(), 1);
    let report = &store.report_calls[0];
    assert_eq!(report.account_id, "acct-1");
    assert!(!report.continuing);
    assert_eq!(
        report.outcome,
        AccountOutcome::QuotaRefusal {
            retry_after_secs: Some(363_240),
            model_scoped: false,
        }
    );
}

#[tokio::test]
async fn blocked_or_removed_pin_denies_even_with_eligible_alternative() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    for (status, reason, deadline, detail) in [
        (
            "spent",
            Some("quota_spent"),
            Some(now + 3600),
            "eligible in about",
        ),
        (
            "quarantined",
            Some("Restricted by provider"),
            None,
            "Restricted by provider",
        ),
        (
            "sign_in_expired",
            Some("Token revoked"),
            None,
            "Token revoked",
        ),
        ("staged", None, None, "still being set up"),
        ("removed", None, None, "removed or is unavailable"),
    ] {
        let mut fixture = pinned_state(Some(("cli", "acct-1")));
        if status != "removed" {
            fixture.routing.accounts.push(RoutingAccountView {
                account_id: "acct-1".to_owned(),
                state: status.to_owned(),
                rank: None,
                deadline,
                reason: reason.map(str::to_owned),
            });
        }
        let state = Arc::new(Mutex::new(fixture));
        let kernel = setup(Arc::clone(&state)).await;
        let result = admit(&kernel, None).await;
        let reason = result.abort_reason.expect("pin should block this turn");
        assert!(!reason.contains("acct-1") && reason.contains("Settings > Accounts"));
        assert!(reason.contains(detail), "{reason}");
        assert!(state.lock().unwrap().acquire_calls.is_empty());
    }
}

#[tokio::test]
async fn a_fresh_cli_session_does_not_fall_back_to_an_unregistered_account() {
    let fixture = FakeAccountsState {
        providers: pinned_state(None).providers,
        acquire_response: Some(AcquireAccountRes::Unavailable {
            code: "no_accounts".to_owned(),
            message: "no eligible accounts".to_owned(),
            retry_after_ms: None,
        }),
        ..Default::default()
    };
    let kernel = setup(Arc::new(Mutex::new(fixture))).await;
    let result = admit(&kernel, None).await;
    assert_eq!(result.model_config.account_id, None);
    assert_eq!(result.abort_reason.as_deref(), Some("no eligible accounts"));
}

#[tokio::test]
async fn no_same_provider_pin_selects_an_eligible_account_without_continuing() {
    for prior in [None, Some(("other-provider", "acct-elsewhere"))] {
        let mut fixture = pinned_state(prior);
        fixture.acquire_response = Some(AcquireAccountRes::Use {
            account_id: "acct-2".to_owned(),
        });
        let state = Arc::new(Mutex::new(fixture));
        let kernel = setup(Arc::clone(&state)).await;
        let result = admit(&kernel, None).await;
        assert_eq!(result.model_config.account_id.as_deref(), Some("acct-2"));
        assert_eq!(result.abort_reason, None);
        let store = state.lock().unwrap();
        assert_eq!(store.acquire_calls.len(), 1);
        assert!(!store.acquire_calls[0].continuing);
    }
}
