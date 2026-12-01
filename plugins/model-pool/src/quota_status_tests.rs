use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes, ModelConfig};
use nacho_kernel::{BoxFuture, Payload, PluginInstance};
use serde_json::json;

use crate::home_card;
use crate::quota::{
    AdmissionConfig, BalanceState, QuotaReading, QuotaRouter, QuotaWindow, now_unix_secs,
};
use crate::quota_status::{AccountQuota, account_quota};
use crate::refresh::{RefreshConfig, RefreshManager};
use crate::store::{AccountRecord, PoolStore, Vendor};
use crate::test_support::{TestHost, cards, new_account, stage_and_activate};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError, VendorRegistry,
};
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

const WEEK: i64 = 604_800;

struct UsageAdapter {
    fetches: AtomicUsize,
    usage: Mutex<Result<QuotaReading, VendorError>>,
}

impl UsageAdapter {
    fn new(usage: Result<QuotaReading, VendorError>) -> Arc<Self> {
        Arc::new(Self {
            fetches: AtomicUsize::new(0),
            usage: Mutex::new(usage),
        })
    }

    fn fetch_count(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }
}

impl VendorAdapter for UsageAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Claude
    }

    fn complete<'a>(
        &'a self,
        _account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async {
            Ok(CompleteRes {
                content: "ok".to_owned(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: None,
            })
        })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("refresh")) })
    }

    fn fetch_usage<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.usage.lock().unwrap().clone()
        })
    }

    fn start_oauth<'a>(
        &'a self,
        _req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("start_oauth")) })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("exchange_oauth")) })
    }
}

fn weekly(observed_at: i64, used: f64) -> QuotaReading {
    QuotaReading {
        observed_at,
        windows: vec![QuotaWindow {
            model: None,
            window_secs: WEEK,
            used_percent: used,
            reset_at: Some(observed_at + WEEK / 2),
        }],
        balance: BalanceState::Subscription,
    }
}

async fn plugin_with(
    adapter: &Arc<UsageAdapter>,
    activate: bool,
) -> (Arc<DynaModelPoolPlugin>, Arc<PoolStore>) {
    let host = TestHost::new().await;
    let store = host.store().await;
    if activate {
        stage_and_activate(
            &store,
            "acc-1",
            Vendor::Claude,
            "aria@example.com",
            9_000_000_000,
        )
        .await;
    } else {
        store
            .stage_account(
                new_account("acc-1", Vendor::Claude, "aria@example.com", 9_000_000_000),
                1_000,
            )
            .await
            .unwrap();
    }
    let mut registry = VendorRegistry::new();
    registry.register(Arc::clone(adapter) as Arc<dyn VendorAdapter>);
    let plugin = Arc::new(DynaModelPoolPlugin::with_parts(
        Arc::clone(&store),
        Arc::new(RefreshManager::new(
            Arc::clone(&store),
            RefreshConfig::default(),
        )),
        Arc::new(QuotaRouter::new(
            Arc::clone(&store),
            AdmissionConfig::default(),
        )),
        registry,
    ));
    host.mount_pool(Arc::clone(&plugin)).await;
    (plugin, store)
}

fn complete_req() -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: "anthropic".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        messages: vec![ChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    }
}

async fn wait_for_fetches(adapter: &UsageAdapter, count: usize) {
    for _ in 0..200 {
        if adapter.fetch_count() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_plain_status_call_fetches_nothing() {
    let adapter = UsageAdapter::new(Ok(weekly(now_unix_secs(), 40.0)));
    let (plugin, _) = plugin_with(&adapter, true).await;
    let accounts = plugin.quota_status(false).await.unwrap();
    assert_eq!(adapter.fetch_count(), 0);
    assert_eq!(accounts.len(), 1);
    assert!(accounts[0].windows.is_empty());
    assert_eq!(accounts[0].observed_at, 0);
}

#[tokio::test]
async fn a_forced_fetch_publishes_the_reading_and_a_plain_call_reuses_it() {
    let adapter = UsageAdapter::new(Ok(weekly(now_unix_secs(), 40.0)));
    let (plugin, _) = plugin_with(&adapter, true).await;
    let accounts = plugin.quota_status(true).await.unwrap();
    assert_eq!(adapter.fetch_count(), 1);
    assert_eq!(accounts[0].windows.len(), 1);
    assert_eq!(accounts[0].windows[0].name, "weekly");
    assert_eq!(accounts[0].windows[0].used_percent, 40.0);
    assert!(accounts[0].windows[0].elapsed_percent.is_some());
    assert!(accounts[0].error.is_none());
    let again = plugin.quota_status(false).await.unwrap();
    assert_eq!(again[0].windows.len(), 1);
}

#[tokio::test]
async fn a_failing_fetch_keeps_the_old_reading_and_reports_the_error() {
    let adapter = UsageAdapter::new(Ok(weekly(now_unix_secs(), 40.0)));
    let (plugin, _) = plugin_with(&adapter, true).await;
    plugin.quota_status(true).await.unwrap();
    *adapter.usage.lock().unwrap() = Err(VendorError::Network("down".to_owned()));
    let accounts = plugin.quota_status(true).await.unwrap();
    assert_eq!(accounts[0].windows.len(), 1);
    assert_eq!(accounts[0].windows[0].used_percent, 40.0);
    assert_eq!(accounts[0].error.as_deref(), Some("network_error"));
}

#[tokio::test]
async fn an_account_that_is_not_active_is_not_fetched() {
    let adapter = UsageAdapter::new(Ok(weekly(now_unix_secs(), 40.0)));
    let (plugin, _) = plugin_with(&adapter, false).await;
    let accounts = plugin.quota_status(true).await.unwrap();
    assert_eq!(adapter.fetch_count(), 0);
    assert_eq!(accounts.len(), 1);
    assert!(accounts[0].windows.is_empty());
}

#[tokio::test]
async fn a_completion_with_a_stale_reading_fetches_once_and_a_fresh_one_does_not() {
    let adapter = UsageAdapter::new(Ok(weekly(now_unix_secs(), 40.0)));
    let (plugin, _) = plugin_with(&adapter, true).await;
    let payload = || Payload::json(&complete_req()).unwrap();
    plugin
        .invoke_service(SERVICE_NAME, "complete", payload())
        .await
        .unwrap();
    wait_for_fetches(&adapter, 1).await;
    assert_eq!(adapter.fetch_count(), 1);
    plugin
        .invoke_service(SERVICE_NAME, "complete", payload())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(adapter.fetch_count(), 1);
}

#[tokio::test]
async fn a_failed_background_fetch_is_not_retried_on_every_completion() {
    let adapter = UsageAdapter::new(Err(VendorError::Network("down".to_owned())));
    let (plugin, _) = plugin_with(&adapter, true).await;
    for _ in 0..3 {
        plugin
            .invoke_service(
                SERVICE_NAME,
                "complete",
                Payload::json(&complete_req()).unwrap(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(adapter.fetch_count(), 1);
    let accounts = plugin.quota_status(false).await.unwrap();
    assert_eq!(accounts[0].error.as_deref(), Some("network_error"));
}

#[tokio::test]
async fn the_refresh_action_fetches_and_reports_a_failure() {
    let adapter = UsageAdapter::new(Err(VendorError::Network("down".to_owned())));
    let (plugin, _) = plugin_with(&adapter, true).await;
    let action = json!({
        "surface_id": "dyna.model-pool.home-card",
        "plugin_id": "dyna.model-pool",
        "service": SERVICE_NAME,
        "action_id": "model_pool.refresh_usage",
    });
    let out = plugin
        .invoke_service(SERVICE_NAME, "ui_action", Payload::json(&action).unwrap())
        .await
        .unwrap();
    let res: serde_json::Value = out.parse_json().unwrap();
    assert_eq!(res["ok"], json!(false));
    assert_eq!(res["message"], json!("network_error"));
    assert_eq!(adapter.fetch_count(), 1);
}

#[tokio::test]
async fn window_names_and_elapsed_come_from_the_window_length() {
    let host = TestHost::new().await;
    let store = host.store().await;
    store
        .stage_account(new_account("a", Vendor::Claude, "x", 9_000_000_000), 1)
        .await
        .unwrap();
    let summary = store.list_summaries(None).unwrap().remove(0);
    let reading = QuotaReading {
        observed_at: 1_000,
        windows: vec![
            QuotaWindow {
                model: None,
                window_secs: 18_000,
                used_percent: 10.0,
                reset_at: Some(1_000 + 9_000),
            },
            QuotaWindow {
                model: None,
                window_secs: WEEK,
                used_percent: 20.0,
                reset_at: None,
            },
            QuotaWindow {
                model: None,
                window_secs: 7_200,
                used_percent: 30.0,
                reset_at: Some(1_000),
            },
            QuotaWindow {
                model: None,
                window_secs: 2_592_000,
                used_percent: 40.0,
                reset_at: None,
            },
        ],
        balance: BalanceState::Subscription,
    };
    let quota = account_quota(&summary, Some(&reading), None, 1_000);
    assert_eq!(quota.windows[0].name, "5-hour");
    assert_eq!(quota.windows[0].elapsed_percent, Some(50.0));
    assert_eq!(quota.windows[1].name, "weekly");
    assert_eq!(quota.windows[1].elapsed_percent, None);
    assert_eq!(quota.windows[2].name, "2h");
    assert_eq!(quota.windows[2].elapsed_percent, Some(100.0));
    assert_eq!(quota.windows[3].name, "monthly");
}

fn quota(label: &str, windows: Vec<crate::quota_status::WindowStatus>) -> AccountQuota {
    AccountQuota {
        account_id: "a".to_owned(),
        label: label.to_owned(),
        vendor: Vendor::Claude,
        state: crate::store::AccountState::Active,
        windows,
        balance: None,
        observed_at: 0,
        error: None,
    }
}

#[test]
fn the_card_with_no_accounts_says_so_and_has_no_button() {
    let card = serde_json::to_string(&home_card::surface(&[], 1_000)).unwrap();
    assert!(card.contains("MODEL USAGE"));
    assert!(card.contains("No model accounts yet"));
    assert!(!card.contains("model_pool.refresh_usage"));
}

#[test]
fn the_card_shows_a_bar_per_window_and_a_refresh_button() {
    let window = crate::quota_status::WindowStatus {
        name: "weekly".to_owned(),
        model: None,
        used_percent: 57.0,
        elapsed_percent: Some(40.0),
        reset_at: Some(1_000 + 90_000),
    };
    let accounts = [
        quota("Claude 3", vec![window]),
        quota("Claude 4", Vec::new()),
    ];
    let card = serde_json::to_string(&home_card::surface(&cards(&accounts), 1_000)).unwrap();
    assert!(card.contains("Weekly · resets in 1d 1h"));
    assert!(card.contains("\"value\":57"));
    assert!(card.contains("Claude 3"));
    assert!(card.contains("Claude · No usage reading yet"));
    assert!(card.contains("model_pool.refresh_usage"));
    assert!(card.contains("compact_icon"));
}

#[test]
fn a_usage_error_reads_as_plain_words() {
    let mut account = quota("Claude 3", Vec::new());
    account.error = Some("network_error".to_owned());
    let card = serde_json::to_string(&home_card::surface(&cards(&[account]), 1_000)).unwrap();
    assert!(card.contains("Couldn't reach Claude for usage."));
    assert!(!card.contains("network_error"));
}

#[test]
fn a_paused_account_on_home_says_why_on_its_subtitle_line() {
    let mut account = quota("Spare Claude", Vec::new());
    account.state = crate::store::AccountState::Quarantined;
    let card = serde_json::to_string(&home_card::surface(&cards(&[account]), 1_000)).unwrap();
    assert!(card.contains("Claude refused its sign-in · Reconnect in Settings"));
    assert!(!card.contains("No usage reading yet"));
}

#[test]
fn a_spent_account_on_home_says_spent_and_its_window_reads_as_reached() {
    let window = crate::quota_status::WindowStatus {
        name: "monthly".to_owned(),
        model: None,
        used_percent: 100.0,
        elapsed_percent: None,
        reset_at: Some(1_000 + 3_600),
    };
    let account = quota("Go 1", vec![window]);
    let card = serde_json::to_string(&home_card::surface(&cards(&[account]), 1_000)).unwrap();
    assert!(card.contains("\"Spent\""));
    assert!(!card.contains("\"Active\""));
    assert!(card.contains("Monthly · limit reached · resets in 1h 0m"));
    assert!(card.contains("\"bg\":\"warning_soft\""));
    assert!(!card.contains("\"type\":\"progress\""));
}
