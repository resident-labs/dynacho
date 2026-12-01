use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::{BoxFuture, KernelError, Payload, PluginInstance};

use crate::home_card;
use crate::quota::{
    AdmissionConfig, BalanceState, QuotaError, QuotaReading, QuotaRouter, QuotaWindow,
    REFRESH_INTERVAL_SECS, REFUSAL_WINDOW_SECS, RouteRequest, now_unix_secs,
};
use crate::store::{AccountRecord, Vendor};
use crate::test_support::{TestHost, cards, complete_req, stage_and_activate};
use crate::vendor::claude::classify_claude_error;
use crate::vendor::codex::classify_codex_vendor_error;
use crate::vendor::{
    ErrorClassification, ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq,
    StartOAuthRes, VendorAdapter, VendorError, default_classify_error,
};
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

const FIVE_HOUR_SECS: i64 = 18_000;
const WEEK_SECS: i64 = 604_800;

#[derive(Clone)]
enum Usage {
    Unavailable,
    Headroom,
    Spent { reset_in: i64 },
}

struct RefusingAdapter {
    refusing: Mutex<Vec<String>>,
    code: &'static str,
    retry_after_secs: Option<u64>,
    usage: Mutex<Usage>,
    fetches: Mutex<Vec<String>>,
}

impl RefusingAdapter {
    fn new(refusing: &[&str], code: &'static str, retry_after_secs: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            refusing: Mutex::new(refusing.iter().map(|id| id.to_string()).collect()),
            code,
            retry_after_secs,
            usage: Mutex::new(Usage::Unavailable),
            fetches: Mutex::new(Vec::new()),
        })
    }

    fn set_usage(&self, usage: Usage) {
        *self.usage.lock().unwrap() = usage;
    }

    fn fetch_count(&self, account_id: &str) -> usize {
        self.fetches
            .lock()
            .unwrap()
            .iter()
            .filter(|id| id.as_str() == account_id)
            .count()
    }
}

impl VendorAdapter for RefusingAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Claude
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async move {
            let refuses = self.refusing.lock().unwrap().contains(&account.id);
            if !refuses {
                return Ok(CompleteRes {
                    content: format!("ok-from-{}", account.id),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".to_owned(),
                    usage: None,
                });
            }
            Err(VendorError::HttpStatus {
                status: 429,
                code: self.code.to_owned(),
                message: "slow down".to_owned(),
                retry_after_secs: self.retry_after_secs,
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
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async move {
            self.fetches.lock().unwrap().push(account.id.clone());
            let now = now_unix_secs();
            match self.usage.lock().unwrap().clone() {
                Usage::Unavailable => Err(VendorError::NotImplemented("fetch_usage")),
                Usage::Headroom => Ok(reading(now, 40.0, now + FIVE_HOUR_SECS)),
                Usage::Spent { reset_in } => Ok(reading(now, 100.0, now + reset_in)),
            }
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

    fn classify_error(&self, err: &VendorError) -> ErrorClassification {
        classify_claude_error(err)
    }
}

fn reading(observed_at: i64, five_hour_used: f64, five_hour_reset: i64) -> QuotaReading {
    QuotaReading {
        observed_at,
        windows: vec![
            QuotaWindow {
                model: None,
                window_secs: FIVE_HOUR_SECS,
                used_percent: five_hour_used,
                reset_at: Some(five_hour_reset),
            },
            QuotaWindow {
                model: None,
                window_secs: WEEK_SECS,
                used_percent: 10.0,
                reset_at: Some(observed_at + 200_000),
            },
        ],
        balance: BalanceState::Subscription,
    }
}

fn refusal_window(model: Option<&str>) -> QuotaWindow {
    QuotaWindow {
        model: model.map(str::to_owned),
        window_secs: REFUSAL_WINDOW_SECS,
        used_percent: 100.0,
        reset_at: None,
    }
}

async fn plugin_with(
    adapter: Arc<RefusingAdapter>,
    accounts: &[&str],
) -> (TestHost, Arc<DynaModelPoolPlugin>) {
    let host = TestHost::new().await;
    let plugin = host.plugin(vec![adapter as Arc<dyn VendorAdapter>]).await;
    for id in accounts {
        stage_and_activate(
            plugin.store(),
            id,
            Vendor::Claude,
            "pool@example.com",
            9_000_000_000,
        )
        .await;
    }
    (host, plugin)
}

async fn complete_via(
    plugin: &DynaModelPoolPlugin,
    model: &str,
    session: &str,
) -> Result<CompleteRes, KernelError> {
    let req = complete_req("anthropic", model, session);
    let out = plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await?;
    out.parse_json()
}

fn route(model: &str) -> RouteRequest {
    RouteRequest {
        vendor: Vendor::Claude,
        model: model.to_owned(),
        session_id: None,
    }
}

fn chosen(plugin: &DynaModelPoolPlugin, model: &str, now: i64) -> Result<String, QuotaError> {
    plugin
        .quota()
        .select_account(&route(model), &HashSet::new(), now)
        .map(|sel| sel.account.id)
}

fn landed(reading: &QuotaReading) -> bool {
    !reading.windows.is_empty()
        && reading
            .windows
            .iter()
            .all(|window| window.window_secs != REFUSAL_WINDOW_SECS)
}

async fn wait_for_fetch(plugin: &DynaModelPoolPlugin, account_id: &str) {
    for _ in 0..200 {
        let now = now_unix_secs();
        let reading = plugin.quota().get_reading(account_id, now).unwrap();
        if plugin.usage.errors().contains_key(account_id)
            || reading.is_some_and(|reading| landed(&reading))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no fetch landed for {account_id}");
}

#[tokio::test]
async fn a_refusal_holds_the_account_until_a_new_reading_arrives() {
    let adapter = RefusingAdapter::new(&["acc-a"], "rate_limit_error", None);
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a", "acc-b"]).await;
    let res = complete_via(&plugin, "claude-sonnet-4", "sess-1")
        .await
        .unwrap();
    assert_eq!(res.content, "ok-from-acc-b");
    wait_for_fetch(&plugin, "acc-a").await;
    assert_eq!(adapter.fetch_count("acc-a"), 1);

    let now = now_unix_secs();
    let reading = plugin.quota().get_reading("acc-a", now).unwrap().unwrap();
    assert_eq!(reading.windows, [refusal_window(None)]);
    assert_eq!(chosen(&plugin, "claude-sonnet-4", now).unwrap(), "acc-b");
    assert!(plugin.quota().get_reading("acc-b", now).unwrap().is_none());
}

#[tokio::test]
async fn a_reading_with_headroom_after_a_refusal_brings_the_account_back() {
    let adapter = RefusingAdapter::new(&["acc-a"], "rate_limit_error", None);
    adapter.set_usage(Usage::Headroom);
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a", "acc-b"]).await;
    complete_via(&plugin, "claude-sonnet-4", "sess-1")
        .await
        .unwrap();
    wait_for_fetch(&plugin, "acc-a").await;
    assert_eq!(adapter.fetch_count("acc-a"), 1);

    let now = now_unix_secs();
    let reading = plugin.quota().get_reading("acc-a", now).unwrap().unwrap();
    assert_eq!(reading.windows.len(), 2);
    assert_eq!(chosen(&plugin, "claude-sonnet-4", now).unwrap(), "acc-a");
}

#[tokio::test]
async fn a_spent_reading_holds_the_account_until_a_later_reading_shows_headroom() {
    let adapter = RefusingAdapter::new(&["acc-a"], "rate_limit_error", None);
    adapter.set_usage(Usage::Spent { reset_in: 7_200 });
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a"]).await;
    let err = complete_via(&plugin, "claude-sonnet-4", "sess-1")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("slow down"), "{err}");
    wait_for_fetch(&plugin, "acc-a").await;

    let now = now_unix_secs();
    let spent = chosen(&plugin, "claude-sonnet-4", now);
    assert!(matches!(
        spent,
        Err(QuotaError::AllSpent {
            retry_after: Some(retry_after)
        }) if retry_after > Duration::from_secs(7_100)
    ));
    adapter.set_usage(Usage::Headroom);
    plugin.quota_status(true).await.unwrap();
    assert_eq!(
        chosen(&plugin, "claude-sonnet-4", now_unix_secs()).unwrap(),
        "acc-a"
    );
}

#[tokio::test]
async fn a_refusal_whose_fetch_fails_releases_the_account_after_the_refresh_interval() {
    let adapter = RefusingAdapter::new(&["acc-a"], "rate_limit_error", None);
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a", "acc-b"]).await;
    complete_via(&plugin, "claude-sonnet-4", "sess-1")
        .await
        .unwrap();
    wait_for_fetch(&plugin, "acc-a").await;
    let now = now_unix_secs();
    assert_eq!(chosen(&plugin, "claude-sonnet-4", now).unwrap(), "acc-b");

    let later = now + REFRESH_INTERVAL_SECS;
    assert_eq!(chosen(&plugin, "claude-sonnet-4", later).unwrap(), "acc-a");
    let views = plugin
        .quota()
        .routing_snapshot(Vendor::Claude, "claude-sonnet-4", later)
        .unwrap();
    let released = views.iter().find(|v| v.account_id == "acc-a").unwrap();
    assert_eq!(released.state, "eligible");
}

#[tokio::test]
async fn a_model_scoped_refusal_holds_only_that_model_until_a_reading_clears_it() {
    let adapter = RefusingAdapter::new(&["acc-a"], "fable_model_rate_limit", None);
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a", "acc-b"]).await;
    complete_via(&plugin, "claude-opus-4", "sess-1")
        .await
        .unwrap();
    wait_for_fetch(&plugin, "acc-a").await;
    let now = now_unix_secs();
    assert_eq!(chosen(&plugin, "claude-opus-4", now).unwrap(), "acc-b");
    assert_eq!(chosen(&plugin, "claude-sonnet-4", now).unwrap(), "acc-a");

    plugin
        .quota()
        .publish_reading("acc-a", reading(now, 40.0, now + FIVE_HOUR_SECS))
        .unwrap();
    assert_eq!(chosen(&plugin, "claude-opus-4", now).unwrap(), "acc-a");
}

#[tokio::test]
async fn two_refusals_in_a_burst_trigger_one_fetch_and_hold_both_models() {
    let adapter = RefusingAdapter::new(&["acc-a"], "fable_model_rate_limit", None);
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a", "acc-b"]).await;
    complete_via(&plugin, "claude-opus-4", "sess-1")
        .await
        .unwrap();
    wait_for_fetch(&plugin, "acc-a").await;
    complete_via(&plugin, "claude-sonnet-4", "sess-2")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(adapter.fetch_count("acc-a"), 1);

    let now = now_unix_secs();
    let reading = plugin.quota().get_reading("acc-a", now).unwrap().unwrap();
    assert_eq!(
        reading.windows,
        [
            refusal_window(Some("claude-opus-4")),
            refusal_window(Some("claude-sonnet-4"))
        ]
    );
    assert_eq!(chosen(&plugin, "claude-opus-4", now).unwrap(), "acc-b");
    assert_eq!(chosen(&plugin, "claude-sonnet-4", now).unwrap(), "acc-b");
}

#[tokio::test]
async fn a_second_refusal_after_a_fetch_showing_headroom_fetches_nothing_more() {
    let adapter = RefusingAdapter::new(&["acc-a"], "fable_model_rate_limit", None);
    adapter.set_usage(Usage::Headroom);
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a", "acc-b"]).await;
    complete_via(&plugin, "claude-opus-4", "sess-1")
        .await
        .unwrap();
    wait_for_fetch(&plugin, "acc-a").await;
    complete_via(&plugin, "claude-sonnet-4", "sess-2")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(adapter.fetch_count("acc-a"), 1);

    let now = now_unix_secs();
    let reading = plugin.quota().get_reading("acc-a", now).unwrap().unwrap();
    assert_eq!(reading.windows.len(), 3);
    assert_eq!(reading.windows[2], refusal_window(Some("claude-sonnet-4")));
    assert_eq!(chosen(&plugin, "claude-sonnet-4", now).unwrap(), "acc-b");
}

#[tokio::test]
async fn a_refusal_keeps_the_accounts_other_windows_for_home() {
    let adapter = RefusingAdapter::new(&["acc-a"], "rate_limit_error", None);
    let (_host, plugin) = plugin_with(adapter.clone(), &["acc-a", "acc-b"]).await;
    let now = now_unix_secs();
    plugin
        .quota()
        .publish_reading("acc-a", reading(now, 40.0, now + FIVE_HOUR_SECS))
        .unwrap();
    complete_via(&plugin, "claude-sonnet-4", "sess-1")
        .await
        .unwrap();

    let accounts = plugin.quota_status(false).await.unwrap();
    let aria = accounts.iter().find(|a| a.account_id == "acc-a").unwrap();
    let names: Vec<&str> = aria.windows.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(names, ["5-hour", "weekly", "refused"]);
    assert_eq!(aria.windows[2].used_percent, 100.0);
    let card = serde_json::to_string(&home_card::surface(&cards(&accounts), now)).unwrap();
    assert!(card.contains("Refused"));
}

#[test]
fn low_credit_is_a_quota_refusal_and_a_codex_capacity_error_cools_for_at_most_a_minute() {
    let low_credit = VendorError::HttpStatus {
        status: 400,
        code: "credit_balance_too_low".to_owned(),
        message: "Your credit balance is too low".to_owned(),
        retry_after_secs: None,
    };
    assert_eq!(
        default_classify_error(&low_credit),
        ErrorClassification::QuotaRefusal {
            retry_after: None,
            model_scoped: false,
        }
    );
    let capacity = VendorError::HttpStatus {
        status: 429,
        code: "turn_rate_limit_exceeded".to_owned(),
        message: "at capacity".to_owned(),
        retry_after_secs: Some(600),
    };
    assert_eq!(
        classify_codex_vendor_error(&capacity),
        ErrorClassification::Cooldown {
            duration: Duration::from_secs(60),
            model_scoped: true,
        }
    );
}

#[tokio::test]
async fn a_refusal_reading_keeps_its_other_windows_and_a_vendor_reset_becomes_the_deadline() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(
        &store,
        "acc-a",
        Vendor::Claude,
        "a@example.com",
        9_000_000_000,
    )
    .await;
    let router = QuotaRouter::new(Arc::clone(&store), AdmissionConfig::default());
    router
        .publish_reading("acc-a", reading(1_000, 40.0, 4_000))
        .unwrap();

    router
        .record_refusal("acc-a", None, Some(1_900), 1_400)
        .unwrap();
    let reading = router.get_reading("acc-a", 1_400).unwrap().unwrap();
    assert_eq!(reading.observed_at, 1_400);
    assert_eq!(reading.windows.len(), 3);
    assert_eq!(reading.windows[2].reset_at, Some(1_900));
    let req = route("claude-sonnet-4");
    let held = router.select_account(&req, &HashSet::new(), 1_450);
    assert!(matches!(
        held,
        Err(QuotaError::AllSpent {
            retry_after: Some(retry_after),
        }) if retry_after == Duration::from_secs(450)
    ));
    let view = router
        .routing_snapshot(Vendor::Claude, "claude-sonnet-4", 1_450)
        .unwrap();
    assert_eq!(view[0].state, "spent");
    assert_eq!(view[0].deadline, Some(1_900));
}

#[tokio::test]
async fn a_refusal_after_the_reading_went_stale_starts_from_no_windows_but_keeps_the_balance() {
    let host = TestHost::new().await;
    let store = host.store().await;
    stage_and_activate(
        &store,
        "acc-a",
        Vendor::Claude,
        "a@example.com",
        9_000_000_000,
    )
    .await;
    let router = QuotaRouter::new(Arc::clone(&store), AdmissionConfig::default());
    let stale = QuotaReading {
        observed_at: 1_000,
        windows: reading(1_000, 40.0, 4_000).windows,
        balance: BalanceState::Prepaid,
    };
    router.publish_reading("acc-a", stale).unwrap();

    router.record_refusal("acc-a", None, None, 10_000).unwrap();
    let fresh = router.get_reading("acc-a", 10_000).unwrap().unwrap();
    assert_eq!(fresh.observed_at, 10_000);
    assert_eq!(fresh.windows, [refusal_window(None)]);
    assert_eq!(fresh.balance, BalanceState::Prepaid);
}

#[tokio::test]
async fn home_drops_the_refused_row_once_the_refusal_has_lapsed() {
    let adapter = RefusingAdapter::new(&["acc-a"], "rate_limit_error", None);
    let (_host, plugin) = plugin_with(adapter, &["acc-a", "acc-b"]).await;
    let now = now_unix_secs();
    let lapsed = now - REFRESH_INTERVAL_SECS - 1;
    plugin
        .quota()
        .record_refusal("acc-a", None, None, lapsed)
        .unwrap();

    let accounts = plugin.quota_status(false).await.unwrap();
    let aria = accounts.iter().find(|a| a.account_id == "acc-a").unwrap();
    assert_eq!(aria.observed_at, lapsed);
    assert!(aria.windows.is_empty(), "{aria:?}");
}
