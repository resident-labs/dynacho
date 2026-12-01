use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes};
use nacho_kernel::{BoxFuture, KernelError, Payload, PluginInstance};

use crate::quota::{QuotaReading, now_unix_secs};
use crate::store::{AccountRecord, Vendor};
use crate::test_support::{TestHost, complete_req, pool_with, stage_and_activate};
use crate::vendor::{
    ErrorClassification, ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq,
    StartOAuthRes, VendorAdapter, VendorError, default_classify_error,
};
use crate::{ACCOUNT_SWITCH_TOPIC, DynaModelPoolPlugin, SERVICE_NAME};

#[derive(Clone)]
enum MockOutcome {
    Ok,
    QuotaRefusal,
    Transient,
}

struct ScriptedAdapter {
    outcomes: Mutex<VecDeque<MockOutcome>>,
    calls: Mutex<Vec<String>>,
}

impl ScriptedAdapter {
    fn new(outcomes: Vec<MockOutcome>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl VendorAdapter for ScriptedAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Claude
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(account.id.clone());
            let outcome = self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(MockOutcome::Ok);
            match outcome {
                MockOutcome::Ok => Ok(CompleteRes {
                    content: format!("ok-from-{}", account.id),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".to_owned(),
                    usage: None,
                }),
                MockOutcome::QuotaRefusal => Err(VendorError::HttpStatus {
                    status: 429,
                    code: "rate_limit_exceeded".to_owned(),
                    message: "quota spent".to_owned(),
                    retry_after_secs: Some(3600),
                }),
                MockOutcome::Transient => Err(VendorError::HttpStatus {
                    status: 503,
                    code: "overloaded".to_owned(),
                    message: "try again".to_owned(),
                    retry_after_secs: None,
                }),
            }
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
        Box::pin(async { Err(VendorError::NotImplemented("fetch_usage")) })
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
        default_classify_error(err)
    }
}

fn continuing_req(session_id: &str) -> CompleteReq {
    let mut req = complete_req("anthropic", "claude-sonnet-4-6", session_id);
    req.messages.push(ChatMessage {
        role: "assistant".to_owned(),
        content: "earlier reply".to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    });
    req.messages.push(ChatMessage {
        role: "user".to_owned(),
        content: "next step".to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    });
    req
}

async fn setup_pool(
    host: &TestHost,
    adapter: Arc<ScriptedAdapter>,
    accounts: &[&str],
) -> Arc<DynaModelPoolPlugin> {
    let plugin =
        Arc::new(pool_with(vec![adapter as Arc<dyn VendorAdapter>]).without_transient_backoff());
    host.mount_pool(Arc::clone(&plugin)).await;
    for id in accounts {
        stage_and_activate(
            plugin.store(),
            id,
            Vendor::Claude,
            &format!("{id}@example.com"),
            9_000_000_000,
        )
        .await;
    }
    plugin
}

async fn call_complete(
    plugin: &DynaModelPoolPlugin,
    req: &CompleteReq,
) -> Result<CompleteRes, KernelError> {
    plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(req).unwrap())
        .await?
        .parse_json()
}

#[tokio::test]
async fn free_request_fails_over_silently_and_binds_affinity() {
    let host = TestHost::new().await;
    let adapter = ScriptedAdapter::new(vec![MockOutcome::QuotaRefusal, MockOutcome::Ok]);
    let plugin = setup_pool(&host, Arc::clone(&adapter), &["acc-a", "acc-b"]).await;

    let req = complete_req("anthropic", "claude-sonnet-4-6", "sess-free");
    let res = call_complete(&plugin, &req).await.unwrap();

    assert_eq!(res.content, "ok-from-acc-b");
    assert_eq!(adapter.calls(), vec!["acc-a", "acc-b"]);
    assert!(host.log.events_on(ACCOUNT_SWITCH_TOPIC).is_empty());
    let affinity = plugin
        .store()
        .get_session_affinity("sess-free", Vendor::Claude)
        .unwrap();
    assert_eq!(affinity.as_deref(), Some("acc-b"));
}

#[tokio::test]
async fn continuing_request_on_refused_affinity_emits_switch_and_never_calls_second() {
    let host = TestHost::new().await;
    let adapter = ScriptedAdapter::new(vec![MockOutcome::QuotaRefusal]);
    let plugin = setup_pool(&host, Arc::clone(&adapter), &["acc-a", "acc-b"]).await;
    plugin
        .quota()
        .bind_session_affinity("sess-1", Vendor::Claude, "acc-a", now_unix_secs())
        .await
        .unwrap();
    plugin
        .quota()
        .set_soft_pin("sess-1", Vendor::Claude, "acc-a")
        .unwrap();

    let err = call_complete(&plugin, &continuing_req("sess-1"))
        .await
        .unwrap_err();
    match err {
        KernelError::Plugin { code, .. } => assert_eq!(code, "account_switch"),
        other => panic!("expected account_switch, got {other:?}"),
    }
    assert_eq!(adapter.calls(), vec!["acc-a"]);
    assert_eq!(
        plugin
            .quota()
            .get_soft_pin("sess-1", Vendor::Claude)
            .unwrap(),
        None
    );
    let events = host.log.events_on(ACCOUNT_SWITCH_TOPIC);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["session_id"], "sess-1");
    assert_eq!(events[0]["vendor"], "claude");
    assert_eq!(events[0]["from_account_id"], "acc-a");
}

#[tokio::test]
async fn continuing_request_with_single_account_returns_quota_spent_without_switch() {
    let host = TestHost::new().await;
    let adapter = ScriptedAdapter::new(vec![MockOutcome::QuotaRefusal]);
    let plugin = setup_pool(&host, Arc::clone(&adapter), &["acc-only"]).await;
    plugin
        .quota()
        .bind_session_affinity("sess-one", Vendor::Claude, "acc-only", now_unix_secs())
        .await
        .unwrap();

    let err = call_complete(&plugin, &continuing_req("sess-one"))
        .await
        .unwrap_err();
    match err {
        KernelError::Plugin { code, .. } => assert_eq!(code, "quota_spent"),
        other => panic!("expected quota_spent, got {other:?}"),
    }
    assert_eq!(adapter.calls(), vec!["acc-only"]);
    assert!(host.log.events_on(ACCOUNT_SWITCH_TOPIC).is_empty());
}

#[tokio::test]
async fn continuing_request_retries_transient_twice_on_same_account_and_succeeds() {
    let host = TestHost::new().await;
    let adapter = ScriptedAdapter::new(vec![
        MockOutcome::Transient,
        MockOutcome::Transient,
        MockOutcome::Ok,
    ]);
    let plugin = setup_pool(&host, Arc::clone(&adapter), &["acc-a", "acc-b"]).await;
    plugin
        .quota()
        .bind_session_affinity("sess-tr", Vendor::Claude, "acc-a", now_unix_secs())
        .await
        .unwrap();

    let res = call_complete(&plugin, &continuing_req("sess-tr"))
        .await
        .unwrap();
    assert_eq!(res.content, "ok-from-acc-a");
    assert_eq!(adapter.calls(), vec!["acc-a", "acc-a", "acc-a"]);
    assert!(host.log.events_on(ACCOUNT_SWITCH_TOPIC).is_empty());
}

#[tokio::test]
async fn mid_conversation_soft_pin_emits_switch_but_vendor_preference_does_not() {
    let host = TestHost::new().await;
    let adapter = ScriptedAdapter::new(vec![MockOutcome::Ok, MockOutcome::Ok]);
    let plugin = setup_pool(&host, Arc::clone(&adapter), &["acc-a", "acc-b"]).await;
    plugin
        .quota()
        .bind_session_affinity("sess-pin", Vendor::Claude, "acc-a", now_unix_secs())
        .await
        .unwrap();

    plugin
        .store()
        .set_preference(Vendor::Claude, "acc-b")
        .await
        .unwrap();
    let res = call_complete(&plugin, &continuing_req("sess-pin"))
        .await
        .unwrap();
    assert_eq!(res.content, "ok-from-acc-a");
    assert!(host.log.events_on(ACCOUNT_SWITCH_TOPIC).is_empty());

    plugin
        .quota()
        .set_soft_pin("sess-pin", Vendor::Claude, "acc-b")
        .unwrap();
    let err = call_complete(&plugin, &continuing_req("sess-pin"))
        .await
        .unwrap_err();
    match err {
        KernelError::Plugin { code, .. } => assert_eq!(code, "account_switch"),
        other => panic!("expected account_switch, got {other:?}"),
    }
    assert_eq!(adapter.calls(), vec!["acc-a"]);
    let events = host.log.events_on(ACCOUNT_SWITCH_TOPIC);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["from_account_id"], "acc-a");
}
