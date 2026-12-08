use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use dyna_accounts::DynaAccountsPlugin;
use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AUTH_RETRY_COOLDOWN_CODE, AccountOutcome, AccountProvider, AccountState,
    AuthKind, MODEL_CAPACITY_COOLDOWN_CODE, ProviderCapability, REGISTER_PROVIDER, REPORT_OUTCOME,
    ROUTING_SNAPSHOT, RegisterProviderReq, ReportOutcomeReq, RoutingAccountView,
    RoutingSnapshotReq, RoutingSnapshotRes, TOPIC_ACCOUNT_SWITCH, UPSERT_ACCOUNT, UpsertAccountReq,
};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::DynaProviderPoolPlugin;

const PROVIDER: &str = "vendor-a";
const MODEL: &str = "test-model";
const SESSION: &str = "s1";

#[derive(Default)]
struct KvStorage {
    entries: Mutex<HashMap<(String, String), Value>>,
}

impl PluginInstance for KvStorage {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.kv-storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned()],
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
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let mut entries = self.entries.lock().unwrap();
            match method {
                "kv_get" => {
                    let req: KvGetReq = input.parse_json()?;
                    let value = entries.get(&(req.namespace, req.key)).cloned();
                    Payload::json(&KvGetRes { value })
                }
                "kv_put" => {
                    let req: KvPutReq = input.parse_json()?;
                    entries.insert((req.namespace, req.key), req.value);
                    Ok(Payload::empty())
                }
                "kv_delete" => {
                    let req: KvDeleteReq = input.parse_json()?;
                    entries.remove(&(req.namespace, req.key));
                    Ok(Payload::empty())
                }
                "kv_list" => {
                    let req: KvListReq = input.parse_json()?;
                    let listed = entries
                        .iter()
                        .filter(|((ns, key), _)| {
                            *ns == req.namespace && key.starts_with(&req.prefix)
                        })
                        .map(|((_, key), value)| KvEntry {
                            key: key.clone(),
                            value: value.clone(),
                        })
                        .collect();
                    Payload::json(&KvListRes { entries: listed })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

struct ServiceStub {
    id: &'static str,
    service: &'static str,
}

impl PluginInstance for ServiceStub {
    fn describe(&self) -> Manifest {
        Manifest {
            id: self.id.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![self.service.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(self.service)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        _method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async { Ok(Payload::empty()) })
    }
}

#[derive(Default)]
struct SwitchRecorder(Arc<Mutex<Vec<Value>>>);

impl PluginInstance for SwitchRecorder {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.switch-recorder".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.subscribe(TOPIC_ACCOUNT_SWITCH)?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        _topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.0.lock().unwrap().push(data.parse_json()?);
            Ok(())
        })
    }
}

async fn register(kernel: &Kernel, plugin: Arc<dyn PluginInstance>) {
    kernel
        .register_plugin(plugin, Payload::empty())
        .await
        .unwrap();
}

async fn call_accounts(kernel: &Kernel, method: &str, body: &impl serde::Serialize) {
    kernel
        .call_service(ACCOUNTS_SERVICE, method, Payload::json(body).unwrap())
        .await
        .unwrap();
}

async fn snapshot(kernel: &Kernel) -> Vec<RoutingAccountView> {
    snapshot_model(kernel, MODEL).await
}

async fn snapshot_model(kernel: &Kernel, model: &str) -> Vec<RoutingAccountView> {
    let res: RoutingSnapshotRes = kernel
        .call_service(
            ACCOUNTS_SERVICE,
            ROUTING_SNAPSHOT,
            Payload::json(&RoutingSnapshotReq {
                provider_id: PROVIDER.to_owned(),
                model: model.to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    res.accounts
}

fn view<'a>(views: &'a [RoutingAccountView], id: &str) -> &'a RoutingAccountView {
    views.iter().find(|v| v.account_id == id).unwrap()
}

fn pre_turn(session: &str, model: &str, turn_id: u64) -> PreTurnPayload {
    PreTurnPayload {
        session_id: session.to_owned(),
        turn_id,
        model_config: ModelConfig {
            provider: PROVIDER.to_owned(),
            model: model.to_owned(),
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

async fn admit(kernel: &Kernel, turn_id: u64) -> PreTurnPayload {
    admit_as(kernel, SESSION, MODEL, turn_id).await
}

async fn admit_as(kernel: &Kernel, session: &str, model: &str, turn_id: u64) -> PreTurnPayload {
    kernel
        .emit(
            topics::AGENT_PRE_TURN,
            Payload::json(&pre_turn(session, model, turn_id)).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn finish(kernel: &Kernel, turn_id: u64, account_id: &str, error: Option<(&str, &str)>) {
    finish_as(kernel, SESSION, turn_id, account_id, error).await;
}

async fn finish_as(
    kernel: &Kernel,
    session: &str,
    turn_id: u64,
    account_id: &str,
    error: Option<(&str, &str)>,
) {
    let mut event = json!({
        "session_id": session,
        "turn_id": turn_id,
        "account_id": account_id,
    });
    if let Some((code, message)) = error {
        event["error"] = json!(message);
        event["error_code"] = json!(code);
    }
    kernel
        .emit(topics::AGENT_DONE, Payload::json(&event).unwrap())
        .await
        .unwrap();
}

async fn seed_provider_and_accounts(kernel: &Kernel) {
    call_accounts(
        kernel,
        REGISTER_PROVIDER,
        &RegisterProviderReq {
            plugin_id: "test.vendor".to_owned(),
            provider: AccountProvider {
                id: PROVIDER.to_owned(),
                name: "Vendor A".to_owned(),
                icon: "sparkles".to_owned(),
                service: "service.test_vendor".to_owned(),
                runtime_id: None,
                auth_kind: AuthKind::SignIn,
                capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
            },
        },
    )
    .await;
    for id in ["acct-1", "acct-2"] {
        call_accounts(
            kernel,
            UPSERT_ACCOUNT,
            &UpsertAccountReq {
                id: id.to_owned(),
                provider_id: PROVIDER.to_owned(),
                label: id.to_owned(),
                identity: format!("{id}@example.test"),
                state: AccountState::Active,
                reason: None,
            },
        )
        .await;
    }
}

struct Fixture {
    kernel: Kernel,
    accounts: Arc<DynaAccountsPlugin>,
    switches: Arc<Mutex<Vec<Value>>>,
}

async fn fixture() -> Fixture {
    let kernel = Kernel::new();
    register(&kernel, Arc::new(KvStorage::default())).await;
    register(
        &kernel,
        Arc::new(ServiceStub {
            id: "test.shell",
            service: "service.ui.shell",
        }),
    )
    .await;
    register(
        &kernel,
        Arc::new(ServiceStub {
            id: "test.session",
            service: services::SESSION,
        }),
    )
    .await;
    let switches = Arc::new(Mutex::new(Vec::new()));
    register(&kernel, Arc::new(SwitchRecorder(Arc::clone(&switches)))).await;
    let accounts = Arc::new(DynaAccountsPlugin::new());
    register(&kernel, Arc::clone(&accounts) as Arc<dyn PluginInstance>).await;
    register(&kernel, Arc::new(DynaProviderPoolPlugin::new())).await;

    seed_provider_and_accounts(&kernel).await;
    Fixture {
        kernel,
        accounts,
        switches,
    }
}

async fn seed_account_wide_hour_limit(kernel: &Kernel, account_id: &str) {
    call_accounts(
        kernel,
        REPORT_OUTCOME,
        &ReportOutcomeReq {
            provider_id: PROVIDER.to_owned(),
            account_id: account_id.to_owned(),
            model: MODEL.to_owned(),
            session_id: None,
            loop_turn_id: None,
            continuing: false,
            outcome: AccountOutcome::QuotaRefusal {
                retry_after_secs: Some(3600),
                model_scoped: false,
            },
        },
    )
    .await;
}

#[tokio::test]
async fn auth_retry_cooldown_keeps_existing_hour_limit_and_does_not_switch_continuing_session() {
    let Fixture {
        kernel,
        accounts,
        switches,
    } = fixture().await;

    let first = admit(&kernel, 1).await;
    let account = first
        .model_config
        .account_id
        .clone()
        .expect("account chosen");
    finish(&kernel, 1, &account, None).await;

    let second = admit(&kernel, 2).await;
    assert_eq!(
        second.model_config.account_id.as_deref(),
        Some(account.as_str())
    );
    let other = if account == "acct-1" {
        "acct-2"
    } else {
        "acct-1"
    };

    seed_account_wide_hour_limit(&kernel, &account).await;
    let limit = accounts
        .store()
        .get_limit(&account)
        .unwrap()
        .expect("hour limit stored");
    assert_eq!(limit.model, None);
    let before = snapshot(&kernel).await;
    assert_eq!(view(&before, &account).state, "spent");
    assert_eq!(view(&before, &account).deadline, Some(limit.until));
    switches.lock().unwrap().clear();

    let error = "upstream http 401 (authentication_error): expired";
    finish(
        &kernel,
        2,
        &account,
        Some((AUTH_RETRY_COOLDOWN_CODE, error)),
    )
    .await;

    assert_eq!(accounts.store().get_limit(&account).unwrap(), Some(limit));
    let after = snapshot(&kernel).await;
    assert_eq!(view(&after, &account).state, "cooldown");
    assert_eq!(view(&after, other).state, "eligible");
    assert!(switches.lock().unwrap().is_empty());
}

const OTHER_MODEL: &str = "other-model";
const OTHER_SESSION: &str = "s2";
const CAPACITY_ERROR: &str = "upstream http 429 (model_at_capacity): busy (retry_after_secs=30)";

async fn assert_capacity_cooldown_keeps_hour_limit(fixture: &Fixture, account: &str) {
    let Fixture {
        kernel,
        accounts,
        switches,
    } = fixture;
    seed_account_wide_hour_limit(kernel, account).await;
    let limit = accounts
        .store()
        .get_limit(account)
        .unwrap()
        .expect("hour limit stored");
    assert_eq!(limit.model, None);
    switches.lock().unwrap().clear();
    finish_as(
        kernel,
        OTHER_SESSION,
        1,
        account,
        Some((MODEL_CAPACITY_COOLDOWN_CODE, CAPACITY_ERROR)),
    )
    .await;

    assert_eq!(accounts.store().get_limit(account).unwrap(), Some(limit));
    let cooled = snapshot_model(kernel, OTHER_MODEL).await;
    assert_eq!(view(&cooled, account).state, "cooldown");
    assert!(switches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn model_capacity_cooldown_is_model_scoped_without_switch_or_limit_overwrite() {
    let fixture = fixture().await;
    let Fixture {
        kernel,
        accounts,
        switches,
    } = &fixture;

    let first = admit(kernel, 1).await;
    assert_eq!(first.abort_reason, None);
    let account = first
        .model_config
        .account_id
        .clone()
        .expect("account chosen");
    finish(kernel, 1, &account, None).await;
    let second = admit(kernel, 2).await;
    assert_eq!(second.abort_reason, None);
    assert_eq!(
        second.model_config.account_id.as_deref(),
        Some(account.as_str())
    );
    let alternate = if account == "acct-1" {
        "acct-2"
    } else {
        "acct-1"
    };
    let limited = admit_as(kernel, OTHER_SESSION, OTHER_MODEL, 1).await;
    assert_eq!(limited.abort_reason, None);
    let limited_account = limited
        .model_config
        .account_id
        .clone()
        .expect("account chosen");

    finish(
        kernel,
        2,
        &account,
        Some((MODEL_CAPACITY_COOLDOWN_CODE, CAPACITY_ERROR)),
    )
    .await;

    assert_eq!(accounts.store().get_limit(&account).unwrap(), None);
    let scoped = snapshot(kernel).await;
    assert_eq!(view(&scoped, &account).state, "cooldown");
    assert_eq!(view(&scoped, alternate).state, "eligible");
    let other = snapshot_model(kernel, OTHER_MODEL).await;
    assert_eq!(view(&other, &account).state, "eligible");
    assert!(switches.lock().unwrap().is_empty());
    assert_capacity_cooldown_keeps_hour_limit(&fixture, &limited_account).await;
}
