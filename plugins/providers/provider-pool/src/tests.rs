mod pinned;

use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, AUTH_RETRY_COOLDOWN_CODE, AccountOutcome, AccountState,
    AccountSummary, AcquireAccountReq, AcquireAccountRes, LIST_ACCOUNT_PROVIDERS, LIST_ACCOUNTS,
    ListAccountProvidersRes, ListAccountsReq, ListAccountsRes, MODEL_CAPACITY_COOLDOWN_CODE,
    REPORT_OUTCOME, ROUTING_SNAPSHOT, ReportOutcomeReq, ReportOutcomeRes, RoutingSnapshotRes,
};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::providers::ProviderErrorKind;
use nacho_contracts::session::CheckpointGetRes;
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

use crate::DynaProviderPoolPlugin;
use crate::manifest::SERVICE;

#[derive(Default)]
struct FakeAccountsState {
    accounts: Vec<AccountSummary>,
    providers: ListAccountProvidersRes,
    checkpoint: Option<serde_json::Value>,
    routing: RoutingSnapshotRes,
    acquire_response: Option<AcquireAccountRes>,
    report_response: Option<ReportOutcomeRes>,
    acquire_calls: Vec<AcquireAccountReq>,
    report_calls: Vec<ReportOutcomeReq>,
}

struct FakeAccountsPlugin {
    state: Arc<Mutex<FakeAccountsState>>,
}

impl PluginInstance for FakeAccountsPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.fake-accounts".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![
                services::STORAGE.to_owned(),
                ACCOUNTS_SERVICE.to_owned(),
                services::SESSION.to_owned(),
            ],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::STORAGE)?;
            ctx.provide_service(ACCOUNTS_SERVICE)?;
            ctx.provide_service(services::SESSION)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move { dispatch_fake(&state, service, method, input) })
    }
}

fn dispatch_fake(
    state: &Arc<Mutex<FakeAccountsState>>,
    service: &str,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match (service, method) {
        (ACCOUNTS_SERVICE, LIST_ACCOUNT_PROVIDERS) => {
            Payload::json(&state.lock().unwrap().providers)
        }
        (ACCOUNTS_SERVICE, ROUTING_SNAPSHOT) => Payload::json(&state.lock().unwrap().routing),
        (services::SESSION, "get_checkpoint") => Payload::json(&CheckpointGetRes {
            checkpoint: state.lock().unwrap().checkpoint.clone(),
        }),
        (ACCOUNTS_SERVICE, LIST_ACCOUNTS) => {
            let req: ListAccountsReq = input.parse_json()?;
            let guard = state.lock().unwrap();
            let accounts = guard
                .accounts
                .iter()
                .filter(|a| {
                    req.provider_id
                        .as_deref()
                        .is_none_or(|p| a.provider_id == p)
                })
                .cloned()
                .collect();
            Payload::json(&ListAccountsRes { accounts })
        }
        (ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT) => {
            let req: AcquireAccountReq = input.parse_json()?;
            let mut guard = state.lock().unwrap();
            guard.acquire_calls.push(req);
            let res = guard
                .acquire_response
                .clone()
                .unwrap_or_else(|| AcquireAccountRes::Use {
                    account_id: "acct-1".to_owned(),
                });
            Payload::json(&res)
        }
        (ACCOUNTS_SERVICE, REPORT_OUTCOME) => {
            let req: ReportOutcomeReq = input.parse_json()?;
            let mut guard = state.lock().unwrap();
            guard.report_calls.push(req);
            let res = guard
                .report_response
                .clone()
                .unwrap_or(ReportOutcomeRes::Ok);
            Payload::json(&res)
        }
        _ => Ok(Payload::empty()),
    }
}

fn account(id: &str, provider_id: &str) -> AccountSummary {
    AccountSummary {
        id: id.to_owned(),
        provider_id: provider_id.to_owned(),
        label: id.to_owned(),
        identity: format!("{id}@example.test"),
        state: AccountState::Active,
        reason: None,
        created_at: 0,
        updated_at: 0,
    }
}

fn pre_turn(session_id: &str, turn_id: u64, provider: &str) -> PreTurnPayload {
    PreTurnPayload {
        session_id: session_id.to_owned(),
        turn_id,
        model_config: ModelConfig {
            provider: provider.to_owned(),
            model: "test-model".to_owned(),
            base_url: None,
            api_key: None,
            account_id: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        external_loop_service: None,
        abort_reason: None,
    }
}

async fn setup(state: Arc<Mutex<FakeAccountsState>>) -> Kernel {
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(FakeAccountsPlugin { state }), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(DynaProviderPoolPlugin::new()), Payload::empty())
        .await
        .unwrap();
    kernel
}

#[tokio::test]
async fn pre_turn_injects_selected_account_and_skips_unpooled_provider() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a")],
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;

    let resolved: PreTurnPayload = kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn("s1", 1, "vendor-a")).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(resolved.model_config.account_id.as_deref(), Some("acct-1"));
    assert!(resolved.abort_reason.is_none());

    let untouched: PreTurnPayload = kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn("s2", 1, "mock")).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(untouched.model_config.account_id.is_none());
    assert!(untouched.abort_reason.is_none());
    assert_eq!(state.lock().unwrap().acquire_calls.len(), 1);
}

#[tokio::test]
async fn agent_done_reports_rate_limited_without_changing_next_turn_admission() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a"), account("acct-2", "vendor-a")],
        report_response: Some(ReportOutcomeRes::Switch {
            from_account_id: "acct-1".to_owned(),
        }),
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;
    emit_pre_turn(&kernel, "s1", 2, "vendor-a").await;
    emit_done_error(
        &kernel,
        "s1",
        1,
        "old refusal",
        ProviderErrorKind::RateLimited.code(),
    )
    .await;
    assert!(state.lock().unwrap().report_calls.is_empty());
    emit_done_error(
        &kernel,
        "s1",
        2,
        "quota hit (retry_after_secs=120)",
        ProviderErrorKind::RateLimited.code(),
    )
    .await;

    let reports = state.lock().unwrap().report_calls.clone();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].continuing);
    assert_eq!(reports[0].loop_turn_id, Some(2));
    assert_eq!(
        reports[0].outcome,
        AccountOutcome::QuotaRefusal {
            retry_after_secs: Some(120),
            model_scoped: false,
        }
    );
    assert_eq!(reports[0].provider_id, "vendor-a");
    assert_eq!(reports[0].account_id, "acct-1");

    emit_pre_turn(&kernel, "s1", 3, "vendor-a").await;
    let store = state.lock().unwrap();
    assert_eq!(store.acquire_calls.len(), 2);
    assert!(store.acquire_calls[1].continuing);
}

#[tokio::test]
async fn agent_done_reports_auth_retry_cooldown_without_quota_refusal() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a"), account("acct-2", "vendor-a")],
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;
    emit_pre_turn(&kernel, "s1", 1, "vendor-a").await;
    emit_done_error(
        &kernel,
        "s1",
        1,
        "upstream http 401 (authentication_error): expired (retry_after_secs=900)",
        AUTH_RETRY_COOLDOWN_CODE,
    )
    .await;
    let reports = state.lock().unwrap().report_calls.clone();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].outcome,
        AccountOutcome::Cooldown {
            duration_ms: 15_000,
            model_scoped: false,
        }
    );
}

#[tokio::test]
async fn agent_done_reports_model_capacity_as_scoped_cooldown_with_carried_duration() {
    for (message, duration_ms) in [
        ("busy (retry_after_secs=25)", 25_000),
        ("busy", 15_000),
        ("busy (retry_after_secs=3600)", 60_000),
    ] {
        let state = Arc::new(Mutex::new(FakeAccountsState {
            accounts: vec![account("acct-1", "vendor-a")],
            ..Default::default()
        }));
        let kernel = setup(Arc::clone(&state)).await;
        emit_pre_turn(&kernel, "s1", 1, "vendor-a").await;
        emit_done_error(&kernel, "s1", 1, message, MODEL_CAPACITY_COOLDOWN_CODE).await;
        let reports = state.lock().unwrap().report_calls.clone();
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0].outcome,
            AccountOutcome::Cooldown {
                duration_ms,
                model_scoped: true,
            }
        );
    }
}

async fn emit_pre_turn(kernel: &Kernel, session_id: &str, turn_id: u64, provider: &str) {
    let _ = kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn(session_id, turn_id, provider)).unwrap(),
        )
        .await
        .unwrap();
}

async fn emit_done_error(kernel: &Kernel, session_id: &str, turn_id: u64, error: &str, code: &str) {
    let _ = kernel
        .emit(
            topics::AGENT_DONE,
            Payload::json(&json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "error": error,
                "error_code": code,
                "account_id": "acct-1"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn clear_session_removes_only_that_sessions_pending_outcome() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a")],
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;
    for session in ["s1", "s2"] {
        emit_pre_turn(&kernel, session, 2, "vendor-a").await;
    }
    kernel
        .call_service(
            SERVICE,
            "clear_session",
            Payload::json(&json!({ "session_id": "s1" })).unwrap(),
        )
        .await
        .unwrap();
    for session in ["s1", "s2"] {
        emit_done_error(
            &kernel,
            session,
            2,
            "quota hit",
            ProviderErrorKind::RateLimited.code(),
        )
        .await;
    }
    let store = state.lock().unwrap();
    assert_eq!(store.report_calls.len(), 1);
    assert_eq!(store.report_calls[0].session_id.as_deref(), Some("s2"));
}

#[tokio::test]
async fn agent_done_reports_auth_expired_as_quarantine() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a")],
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;

    let _ = kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn("s1", 1, "vendor-a")).unwrap(),
        )
        .await
        .unwrap();

    let _ = kernel
        .emit(
            topics::AGENT_DONE,
            Payload::json(&json!({
                "session_id": "s1",
                "turn_id": 1,
                "error": "token revoked",
                "error_code": ProviderErrorKind::AuthExpired.code(),
                "account_id": "acct-1"
            }))
            .unwrap(),
        )
        .await
        .unwrap();

    let reports = state.lock().unwrap().report_calls.clone();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].outcome,
        AccountOutcome::Quarantine {
            permanent: false,
            reason: "token revoked".to_owned(),
            allow_switch: true,
        }
    );
}

#[tokio::test]
async fn pre_turn_aborts_on_switch_and_cooldown() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a")],
        acquire_response: Some(AcquireAccountRes::Switch {
            from_account_id: "acct-1".to_owned(),
        }),
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;

    let switched: PreTurnPayload = kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn("s1", 2, "vendor-a")).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(
        switched
            .abort_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("account_switch:") && !r.contains("acct-1"))
    );

    state.lock().unwrap().acquire_response = Some(AcquireAccountRes::Cooldown {
        retry_after_ms: 5000,
    });
    let cooling: PreTurnPayload = kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn("s2", 1, "vendor-a")).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(
        cooling
            .abort_reason
            .as_deref()
            .is_some_and(|r| r.contains("cooling down"))
    );
}

#[tokio::test]
async fn agent_done_success_reports_success_outcome() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a")],
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;

    let _ = kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn("s1", 1, "vendor-a")).unwrap(),
        )
        .await
        .unwrap();
    let _ = kernel
        .emit(
            topics::AGENT_DONE,
            Payload::json(&json!({
                "session_id": "s1",
                "turn_id": 1,
                "answer": "done"
            }))
            .unwrap(),
        )
        .await
        .unwrap();

    let reports = state.lock().unwrap().report_calls.clone();
    assert_eq!(reports.len(), 1);
    assert!(!reports[0].continuing);
    assert_eq!(reports[0].outcome, AccountOutcome::Success);
}

#[tokio::test]
async fn agent_done_reports_account_restricted_without_switching() {
    let state = Arc::new(Mutex::new(FakeAccountsState {
        accounts: vec![account("acct-1", "vendor-a"), account("acct-2", "vendor-a")],
        ..Default::default()
    }));
    let kernel = setup(Arc::clone(&state)).await;
    emit_pre_turn(&kernel, "s1", 2, "vendor-a").await;
    emit_done_error(&kernel, "s1", 2, "403 restricted", "account_restricted").await;

    let reports = state.lock().unwrap().report_calls.clone();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].continuing);
    assert_eq!(
        reports[0].outcome,
        AccountOutcome::Quarantine {
            permanent: true,
            reason: "403 restricted".to_owned(),
            allow_switch: false,
        }
    );
}
