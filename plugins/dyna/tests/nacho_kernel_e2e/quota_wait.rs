use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dyna_accounts::DynaAccountsPlugin;
use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, AccountProvider, AcquireAccountReq, AcquireAccountRes,
    AuthKind, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes, ProviderCapability,
    REGISTER_PROVIDER, REPORT_OUTCOME, START_AVAILABILITY, StartAvailability,
    StartAvailabilityRequest, UPSERT_ACCOUNT,
};
use dyna_room::api::{ListSessionsRes, SessionDeferred};
use dyna_rooms::DynaRoomsNativePlugin;
use dyna_session_contracts::{
    ApiProfileBinding, METHOD_STAGE_API_TURN, PROFILES_SERVICE, StageApiTurnReq, StageApiTurnRes,
};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersRes, CancelTimerRes, ScheduleTimerRes};
use nacho_contracts::ui::UiActionRes;
use nacho_host_local::capabilities::LocalTimerPlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use nacho_ui_registry::UiRegistryNativePlugin;
use nacho_ui_shell::ShellNativePlugin;
use serde_json::{Value, json};

use super::{wait_for_feed_text, wait_for_llm_calls};
use crate::support::{
    MockCodeModePlugin, MockLlmPlugin, MockProfilesPlugin, SERVICE_ROOMS, call_json,
    create_room_ids, mock_model_config, mount_base_kernel_with_profiles,
};

const ROOMS: &str = "dyna.rooms";
const TICK: Duration = Duration::from_secs(60);
const PRESSURE_TIMERS: usize = 63;
const DISPLAY_RETRY_AT_MS: i64 = 4_102_444_800_000;
const INPUT: &str = "Hold this input until the provider is usable";
const REPLY: &str = "Processed the previously queued input";
const ACCOUNT_ID: &str = "test-quota-account";
const UI_SHELL: &str = "service.ui.shell";

struct ManagedProfiles;

impl PluginInstance for ManagedProfiles {
    fn describe(&self) -> Manifest {
        MockProfilesPlugin.describe()
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        MockProfilesPlugin.mount(ctx, config)
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == "dyna.profiles.lookup" && data.parse_json::<Value>()?["method"] == "resolve"
            {
                let model_config = mock_model_config();
                let binding = ApiProfileBinding {
                    provider_id: model_config.provider.clone(),
                    model: model_config.model.clone(),
                    reasoning_effort: None,
                    codemode_only: false,
                };
                return Ok(InterceptOutcome::Halt(Payload::json(&json!({
                    "model_config": model_config,
                    "api_binding": binding,
                }))?));
            }
            MockProfilesPlugin.on_intercept(topic, data).await
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method == METHOD_STAGE_API_TURN {
                let req: StageApiTurnReq = input.parse_json()?;
                assert_eq!(req.binding.provider_id, mock_model_config().provider);
                assert_eq!(req.account_id, ACCOUNT_ID);
                let model_config = nacho_contracts::llm::ModelConfig {
                    provider: PROFILES_SERVICE.to_owned(),
                    model: format!("turn:{}:{}", req.session_id, req.turn_id),
                    account_id: Some(req.account_id),
                    ..mock_model_config()
                };
                return Payload::json(&StageApiTurnRes { model_config });
            }
            MockProfilesPlugin
                .invoke_service(service, method, input)
                .await
        })
    }
}

fn quota_provider() -> AccountProvider {
    AccountProvider {
        id: mock_model_config().provider,
        name: "Test provider".to_owned(),
        icon: "sparkles".to_owned(),
        service: services::LLM.to_owned(),
        runtime_id: None,
        auth_kind: AuthKind::SignIn,
        capabilities: vec![ProviderCapability::QuotaHandoff],
    }
}

#[derive(Default)]
struct SwitchingAccounts {
    usable: AtomicBool,
    probes: AtomicUsize,
    unknown_reset_session: OnceLock<String>,
}

impl PluginInstance for SwitchingAccounts {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.switching-accounts".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![ACCOUNTS_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(ACCOUNTS_SERVICE)?;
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
            match method {
                LIST_ACCOUNT_PROVIDERS => Payload::json(&ListAccountProvidersRes {
                    providers: vec![quota_provider()],
                }),
                ACQUIRE_ACCOUNT => {
                    let req: AcquireAccountReq = input.parse_json()?;
                    assert_eq!(req.provider_id, quota_provider().id);
                    assert!(
                        self.usable.load(Ordering::Relaxed),
                        "acquisition before a usable probe"
                    );
                    Payload::json(&AcquireAccountRes::Use {
                        account_id: ACCOUNT_ID.to_owned(),
                    })
                }
                START_AVAILABILITY => {
                    let req = input.parse_json::<StartAvailabilityRequest>()?;
                    assert_eq!(req.provider_id, mock_model_config().provider);
                    self.probes.fetch_add(1, Ordering::Relaxed);
                    let availability = if self.usable.load(Ordering::Relaxed) {
                        StartAvailability::Usable
                    } else {
                        StartAvailability::Wait {
                            provider_name: quota_provider().name,
                            retry_at_ms: (self
                                .unknown_reset_session
                                .get_or_init(|| req.session_id.clone())
                                != &req.session_id)
                                .then_some(DISPLAY_RETRY_AT_MS),
                        }
                    };
                    Payload::json(&availability)
                }
                _ => Err(KernelError::plugin("unknown_method", method)),
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn minute_tick_releases_66_persisted_waits_under_full_rooms_timer_budget()
-> Result<(), KernelError> {
    const COUNT: usize = 66;
    let llm = Arc::new(MockLlmPlugin::default());
    let accounts = Arc::new(SwitchingAccounts::default());
    let kernel = mount_quota_kernel(llm.clone()).await?;
    let _ = kernel
        .register_plugin(accounts.clone(), Payload::empty())
        .await?;
    mount(&kernel, DynaRoomsNativePlugin::new()).await?;
    fill_rooms_timer_budget(&kernel).await?;

    let mut sessions = Vec::with_capacity(COUNT);
    for _ in 0..COUNT {
        let ids = create_room_ids(&kernel).await?;
        llm.push(REPLY, Vec::new());
        owner_dm(&kernel, &ids).await?;
        sessions.push(ids);
    }
    let mut unknown_reset_times = 0;
    for ids in &sessions {
        let deferred = wait_for_deferral(&kernel, ids).await?;
        match deferred.retry_at_ms {
            Some(retry_at_ms) => assert_eq!(retry_at_ms, DISPLAY_RETRY_AT_MS),
            None => unknown_reset_times += 1,
        }
    }
    assert_eq!(unknown_reset_times, 1);
    assert_eq!(accounts.probes.load(Ordering::Relaxed), COUNT);
    assert!(llm.recorded().is_empty());
    verify_rooms_timer_budget(&kernel).await?;

    kernel.unload(ROOMS).await?;
    mount(&kernel, DynaRoomsNativePlugin::new()).await?;
    await_startup_probes(&accounts, 2 * COUNT).await?;
    for ids in &sessions {
        assert!(stored_wait(&kernel, ids).await?.is_some());
    }
    assert!(llm.recorded().is_empty());
    fill_rooms_timer_budget(&kernel).await?;
    accounts.usable.store(true, Ordering::Relaxed);
    let half_tick = TICK / 2;
    tokio::time::sleep(half_tick).await;
    assert_eq!(accounts.probes.load(Ordering::Relaxed), 2 * COUNT);
    assert!(llm.recorded().is_empty());

    tokio::time::sleep(half_tick + Duration::from_millis(1)).await;
    let calls = wait_for_llm_calls(&llm, COUNT).await?;
    assert_eq!(calls.len(), COUNT);
    for ids in &sessions {
        wait_for_feed_text(&kernel, &ids.0, REPLY).await?;
        assert!(stored_wait(&kernel, ids).await?.is_none());
    }
    assert_eq!(llm.recorded().len(), COUNT);
    assert_eq!(accounts.probes.load(Ordering::Relaxed), 4 * COUNT);
    assert_budget_full(&kernel).await;
    verify_next_tick_drains_completion(&kernel).await?;
    assert_eq!(llm.recorded().len(), COUNT);
    verify_rooms_timer_budget(&kernel).await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn settings_try_again_releases_queued_input_on_next_minute_tick_without_new_input()
-> Result<(), KernelError> {
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push(REPLY, Vec::new());
    let kernel = mount_quota_kernel(llm.clone()).await?;
    mount(&kernel, UiRegistryNativePlugin::new()).await?;
    mount(&kernel, ShellNativePlugin::new()).await?;
    mount(&kernel, DynaAccountsPlugin::new()).await?;
    seed_limited_account(&kernel).await?;
    mount(&kernel, DynaRoomsNativePlugin::new()).await?;
    let ids = create_room_ids(&kernel).await?;
    owner_dm(&kernel, &ids).await?;
    let deferred = wait_for_deferral(&kernel, &ids).await?;
    assert_eq!(deferred.provider_id, mock_model_config().provider);
    assert_eq!(deferred.provider_name, quota_provider().name);
    assert!(deferred.retry_at_ms.is_some());
    let summary: ListSessionsRes = call_json(
        &kernel,
        SERVICE_ROOMS,
        "list_sessions",
        json!({ "room_id": ids.0 }),
    )
    .await?;
    assert_eq!(
        summary.sessions[0].deferred.as_ref().map(|d| d.retry_at_ms),
        Some(deferred.retry_at_ms)
    );
    assert!(llm.recorded().is_empty());

    let res: UiActionRes = call_json(
        &kernel,
        services::UI,
        "dispatch_action",
        rendered_try_again(&kernel).await?,
    )
    .await?;
    assert!(res.ok, "Try again failed: {res:?}");
    tokio::time::sleep(TICK / 2).await;
    assert!(
        llm.recorded().is_empty(),
        "action dispatched before the minute tick"
    );
    assert!(stored_wait(&kernel, &ids).await?.is_some());
    tokio::time::sleep(TICK / 2 + Duration::from_millis(1)).await;

    let feed = wait_for_feed_text(&kernel, &ids.0, REPLY).await?;
    assert_eq!(
        feed.iter()
            .filter(|entry| entry["post"]["text"] == REPLY)
            .count(),
        1
    );
    let calls = llm.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].config.account_id.as_deref(), Some(ACCOUNT_ID));
    assert!(
        calls[0]
            .messages
            .iter()
            .any(|msg| msg.content.contains(INPUT))
    );
    assert!(stored_wait(&kernel, &ids).await?.is_none());
    Ok(())
}

async fn mount_quota_kernel(llm: Arc<MockLlmPlugin>) -> Result<Kernel, KernelError> {
    let kernel = mount_base_kernel_with_profiles(
        llm,
        Arc::new(MockCodeModePlugin::default()),
        ManagedProfiles,
    )
    .await?;
    mount(&kernel, LocalTimerPlugin::new(kernel.clone())).await?;
    Ok(kernel)
}

async fn await_startup_probes(
    accounts: &SwitchingAccounts,
    expected: usize,
) -> Result<(), KernelError> {
    for _ in 0..300 {
        let count = accounts.probes.load(Ordering::Relaxed);
        if count >= expected {
            assert_eq!(count, expected);
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
    Err(KernelError::plugin(
        "missing_startup_probes",
        format!("expected {expected} probes after remount"),
    ))
}

pub(super) async fn verify_next_tick_drains_completion(kernel: &Kernel) -> Result<(), KernelError> {
    let (room_id, session_id) = create_room_ids(kernel).await?;
    let _: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_set_paused",
        json!({ "room_id": room_id, "paused": true }),
    )
    .await?;
    let text = "Completion drained by the rearmed minute tick";
    let key = format!("completion/{session_id}/test-job");
    let _: Value = call_json(
        kernel,
        services::STORAGE,
        "kv_put",
        json!({
            "namespace": "dyna_rooms_index",
            "key": key,
            "value": {
                "room_id": room_id, "session_id": session_id,
                "job": { "id": "test-job", "status": "finished" }, "text": text, "immediate": false,
            },
        }),
    )
    .await?;
    tokio::time::sleep(TICK + Duration::from_millis(1)).await;
    wait_for_feed_text(kernel, &room_id, text).await?;
    let record: Value = call_json(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({
            "namespace": "dyna_rooms_index", "key": key,
        }),
    )
    .await?;
    assert!(record["value"].is_null());
    Ok(())
}

pub(super) async fn mount(
    kernel: &Kernel,
    instance: impl PluginInstance + 'static,
) -> Result<(), KernelError> {
    let _ = kernel
        .register_plugin(Arc::new(instance), Payload::empty())
        .await?;
    Ok(())
}

async fn owner_dm(kernel: &Kernel, (room, session): &(String, String)) -> Result<(), KernelError> {
    let _: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_dm",
        json!({ "room_id": room, "session_id": session, "text": INPUT }),
    )
    .await?;
    Ok(())
}

async fn stored_wait(
    kernel: &Kernel,
    (room, session): &(String, String),
) -> Result<Option<SessionDeferred>, KernelError> {
    let res: Value = call_json(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({
            "namespace": format!("dyna_rooms_work_{room}"),
            "key": format!("quota_wait/{session}"),
        }),
    )
    .await?;
    serde_json::from_value(res["value"].clone())
        .map_err(|err| KernelError::plugin("invalid_wait", err.to_string()))
}

async fn wait_for_deferral(
    kernel: &Kernel,
    ids: &(String, String),
) -> Result<SessionDeferred, KernelError> {
    for _ in 0..300 {
        if let Some(deferred) = stored_wait(kernel, ids).await? {
            return Ok(deferred);
        }
        tokio::task::yield_now().await;
    }
    Err(KernelError::plugin(
        "missing_quota_wait",
        format!("no quota wait for {}", ids.1),
    ))
}

async fn fill_rooms_timer_budget(kernel: &Kernel) -> Result<(), KernelError> {
    for n in 0..PRESSURE_TIMERS {
        schedule_pressure_timer(kernel, n).await?;
    }
    assert_budget_full(kernel).await;
    Ok(())
}

async fn verify_rooms_timer_budget(kernel: &Kernel) -> Result<(), KernelError> {
    assert_budget_full(kernel).await;
    for n in 0..PRESSURE_TIMERS {
        let res: CancelTimerRes = call_json(
            kernel,
            services::TIMER,
            "cancel",
            json!({ "timer_id": pressure_id(n) }),
        )
        .await?;
        assert!(res.cancelled, "pressure timer {n} was displaced");
    }
    let res: CancelOwnerTimersRes = call_json(
        kernel,
        services::TIMER,
        "cancel_owner",
        json!({ "owner_plugin_id": ROOMS }),
    )
    .await?;
    assert_eq!(res.cancelled, 1, "only the minute tick should remain");
    Ok(())
}

pub(super) async fn assert_budget_full(kernel: &Kernel) {
    assert!(matches!(
        schedule_pressure_timer(kernel, PRESSURE_TIMERS).await,
        Err(KernelError::Plugin { code, .. }) if code == "timer_limit"
    ));
}

fn pressure_id(n: usize) -> String {
    format!("test.rooms.pressure-{n}")
}

async fn schedule_pressure_timer(
    kernel: &Kernel,
    n: usize,
) -> Result<ScheduleTimerRes, KernelError> {
    call_json(
        kernel,
        services::TIMER,
        "schedule",
        json!({
            "timer_id": pressure_id(n),
            "delay_ms": 600_000,
            "topic": "test.rooms.pressure",
            "payload": {},
            "owner_plugin_id": ROOMS,
        }),
    )
    .await
}

async fn seed_limited_account(kernel: &Kernel) -> Result<(), KernelError> {
    let config = mock_model_config();
    let _ = kernel
        .call_service(
            ACCOUNTS_SERVICE,
            REGISTER_PROVIDER,
            Payload::json(&json!({
                "plugin_id": "test.llm",
                "provider": quota_provider(),
            }))?,
        )
        .await?;
    let _ = kernel
        .call_service(
            ACCOUNTS_SERVICE,
            UPSERT_ACCOUNT,
            Payload::json(&json!({
                "id": ACCOUNT_ID,
                "provider_id": config.provider,
                "label": "Quota account",
                "identity": "test",
                "state": "active",
            }))?,
        )
        .await?;
    let _: Value = call_json(
        kernel,
        ACCOUNTS_SERVICE,
        REPORT_OUTCOME,
        json!({
            "provider_id": config.provider,
            "account_id": ACCOUNT_ID,
            "model": config.model,
            "outcome": { "kind": "quota_refusal", "retry_after_secs": 86_400 },
        }),
    )
    .await?;
    Ok(())
}

async fn rendered_try_again(kernel: &Kernel) -> Result<Value, KernelError> {
    let extensions: Value = call_json(kernel, UI_SHELL, "list_extensions", Value::Null).await?;
    let slot = extensions["settings_sections"]
        .as_array()
        .and_then(|sections| sections.iter().find(|section| section["id"] == "accounts"))
        .and_then(|section| section["slot"].as_str())
        .ok_or_else(|| {
            KernelError::plugin(
                "missing_accounts_section",
                "Accounts did not register a Settings section",
            )
        })?;
    let surface: Value =
        call_json(kernel, UI_SHELL, "render_slot", json!({ "slot": slot })).await?;
    let button = find_try_again(&surface["nodes"]).ok_or_else(|| {
        KernelError::plugin("missing_try_again", "Settings did not render Try again")
    })?;
    Ok(json!({
        "surface_id": button["id"],
        "plugin_id": button["plugin_id"],
        "service": button["service"],
        "action_id": button["action_id"],
        "payload": button["payload"],
    }))
}

fn find_try_again(nodes: &Value) -> Option<&Value> {
    if nodes["type"] == "action_button" && nodes["label"] == "Try again" {
        return Some(nodes);
    }
    match nodes {
        Value::Array(nodes) => nodes.iter().find_map(find_try_again),
        Value::Object(node) => node.values().find_map(find_try_again),
        _ => None,
    }
}
