use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use nacho_kernel::{BoxFuture, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::http_client::{
    HttpClientError, HttpMethod, HttpRequest, HttpResponse, HttpTransport, RedirectMode,
};
use dyna_accounts_contracts::{BalanceState, QuotaWindow};
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::test_support::{TestHost, complete_req};
use crate::vendor::opencode_go::{
    OPENCODE_GO_DEFAULT_ROOT, OPENCODE_GO_SERVICE, OpenCodeGoAdapter, parse_opencode_usage,
    service_to_vendor_err,
};
use crate::vendor::{
    ErrorClassification, StartOAuthReq, VendorAdapter, VendorError, default_classify_error,
};

const KEY: &str = "sk-opencode-go-test-key-1234";
const ROOT: &str = "https://opencode.test/";

struct FakeOpenCode {
    requests: Mutex<Vec<(String, Value)>>,
    answers: Mutex<VecDeque<Result<Value, KernelError>>>,
}

impl FakeOpenCode {
    fn new(answers: Vec<Result<Value, KernelError>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            answers: Mutex::new(answers.into_iter().collect()),
        })
    }

    fn requests(&self) -> Vec<(String, Value)> {
        self.requests.lock().unwrap().clone()
    }
}

impl PluginInstance for FakeOpenCode {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.opencode_go".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![OPENCODE_GO_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: nacho_kernel::Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(OPENCODE_GO_SERVICE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != OPENCODE_GO_SERVICE {
                return Err(KernelError::ServiceNotFound(service.to_owned()));
            }
            let value: Value = input.parse_json()?;
            self.requests
                .lock()
                .unwrap()
                .push((method.to_owned(), value));
            let next = self
                .answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(KernelError::plugin("kernel", "empty mock queue")));
            let value = next?;
            Payload::json(&value)
        })
    }
}

struct QueueTransport {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<Result<HttpResponse, HttpClientError>>>,
}

impl QueueTransport {
    fn new(responses: Vec<Result<HttpResponse, HttpClientError>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().collect()),
        })
    }

    fn taken(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for QueueTransport {
    fn send<'a>(
        &'a self,
        req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpClientError>> {
        self.requests.lock().unwrap().push(req);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(HttpClientError::Transport("empty mock queue".to_owned())));
        Box::pin(async move { next })
    }
}

fn account() -> AccountRecord {
    AccountRecord {
        id: "acc-go-1".to_owned(),
        vendor: Vendor::OpenCodeGo,
        label: "OpenCode Go · key ending 1234".to_owned(),
        identity: "0123456789abcdef".to_owned(),
        created_at: 1,
        state: AccountState::Active,
        grant: TokenGrant {
            access_token: SecretString::new(KEY),
            refresh_token: SecretString::new(""),
            expires_at: i64::MAX,
        },
        vendor_meta_json: "{}".to_owned(),
        quarantine_reason: None,
        updated_at: 1,
    }
}

async fn adapter_with(fake: Arc<FakeOpenCode>) -> (OpenCodeGoAdapter, TestHost) {
    let host = TestHost::new().await;
    host.kernel
        .register_plugin(fake as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    let ctx = host.capture_context();
    let adapter = OpenCodeGoAdapter::new(
        QueueTransport::new(Vec::new()) as Arc<dyn HttpTransport>,
        ROOT,
    )
    .with_context(ctx);
    (adapter, host)
}

async fn complete_err(fake: Arc<FakeOpenCode>) -> VendorError {
    let (adapter, _host) = adapter_with(fake).await;
    adapter
        .complete(&account(), complete_req("opencode-go", "glm-5.3", "sess-9"))
        .await
        .unwrap_err()
}

#[tokio::test]
async fn complete_forwards_the_key_the_inference_root_and_the_session() {
    let fake = FakeOpenCode::new(vec![Ok(
        json!({"content": "ok-from-go", "finish_reason": "stop"}),
    )]);
    let (adapter, _host) = adapter_with(Arc::clone(&fake)).await;

    let res = adapter
        .complete(&account(), complete_req("opencode-go", "glm-5.3", "sess-9"))
        .await
        .unwrap();
    assert_eq!(res.content, "ok-from-go");

    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "complete");
    let config = &requests[0].1["config"];
    assert_eq!(config["api_key"], KEY);
    assert_eq!(config["base_url"], "https://opencode.test/inference/go");
    assert_eq!(config["model"], "glm-5.3");
    assert_eq!(config["provider"], "opencode-go");
    assert_eq!(requests[0].1["stream_session_id"], "sess-9");
    assert_eq!(requests[0].1["messages"][0]["content"], "hi");
}

#[tokio::test]
async fn plugin_errors_classify_by_http_status_code() {
    let cases: [(&str, ErrorClassification); 6] = [
        ("http_401", ErrorClassification::Unauthorized),
        (
            "http_429",
            ErrorClassification::QuotaRefusal {
                retry_after: None,
                model_scoped: false,
            },
        ),
        (
            "http_402",
            ErrorClassification::QuotaRefusal {
                retry_after: None,
                model_scoped: false,
            },
        ),
        ("http_503", ErrorClassification::Transient),
        ("kernel", ErrorClassification::Transient),
        ("http_404", ErrorClassification::Fatal),
    ];
    for (code, expected) in cases {
        let fake = FakeOpenCode::new(vec![Err(KernelError::plugin(code, "upstream said no"))]);
        let err = complete_err(fake).await;
        assert_eq!(default_classify_error(&err), expected, "{code}");
    }
}

#[tokio::test]
async fn a_429_keeps_its_status_and_code_and_a_transport_fault_is_a_network_error() {
    let fake = FakeOpenCode::new(vec![Err(KernelError::plugin("http_429", "rate limited"))]);
    assert_eq!(
        complete_err(fake).await,
        VendorError::HttpStatus {
            status: 429,
            code: "http_429".to_owned(),
            message: "rate limited".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(
        service_to_vendor_err(KernelError::ServiceNotFound("x".to_owned())),
        VendorError::Network("service 'x' not found".to_owned())
    );
    assert_eq!(
        service_to_vendor_err(KernelError::plugin("http_418", "teapot")),
        VendorError::HttpStatus {
            status: 418,
            code: "http_418".to_owned(),
            message: "teapot".to_owned(),
            retry_after_secs: None,
        }
    );
}

#[test]
fn usage_windows_come_from_rolling_weekly_and_monthly() {
    let body = json!({"usage": {
        "rolling": {"status": "ok", "percent": 12, "resetsAt": "2026-10-06T14:00:00Z"},
        "weekly": {"status": "ok", "percent": 0, "resetsAt": "2026-10-13T12:00:00Z"},
        "monthly": {"status": "ok", "percent": 40.5, "resetsAt": "2026-10-22T00:00:00Z"}
    }});
    let now = 1_791_291_600;
    let reading = parse_opencode_usage(body.to_string().as_bytes(), now).unwrap();
    assert_eq!(reading.observed_at, now);
    assert_eq!(reading.balance, BalanceState::Subscription);
    assert_eq!(
        reading.windows,
        [
            QuotaWindow {
                model: None,
                window_secs: 18_000,
                used_percent: 12.0,
                reset_at: Some(1_791_295_200),
            },
            QuotaWindow {
                model: None,
                window_secs: 604_800,
                used_percent: 0.0,
                reset_at: None,
            },
            QuotaWindow {
                model: None,
                window_secs: 2_592_000,
                used_percent: 40.5,
                reset_at: Some(1_792_627_200),
            },
        ]
    );
}

#[test]
fn a_rate_limited_window_counts_as_spent_even_without_a_percent() {
    let body = json!({"usage": {
        "rolling": {"status": "rate-limited", "percent": 37, "resetsAt": 1_791_295_200},
        "weekly": {"status": "rate-limited"}
    }});
    let reading = parse_opencode_usage(body.to_string().as_bytes(), 1_791_291_600).unwrap();
    let used: Vec<(i64, f64)> = reading
        .windows
        .iter()
        .map(|w| (w.window_secs, w.used_percent))
        .collect();
    assert_eq!(used, [(18_000, 100.0), (604_800, 100.0)]);
    assert_eq!(reading.windows[0].reset_at, Some(1_791_295_200));
    assert_eq!(reading.windows[1].reset_at, None);
}

#[test]
fn an_unknown_shape_is_no_window_and_a_reset_out_of_range_is_dropped() {
    for body in [
        json!({}),
        json!({"usage": {}}),
        json!({"usage": {"rolling": {"status": "ok"}}}),
        json!({"rollingUsage": 10, "usagePercent": 10}),
    ] {
        let reading = parse_opencode_usage(body.to_string().as_bytes(), 1_791_291_600).unwrap();
        assert!(reading.windows.is_empty(), "{body}");
    }
    let stale = json!({"usage": {"rolling": {"status": "ok", "percent": 50, "resetsAt": "2027-01-01T00:00:00Z"}}});
    let reading = parse_opencode_usage(stale.to_string().as_bytes(), 1_791_291_600).unwrap();
    assert_eq!(reading.windows.len(), 1);
    assert_eq!(reading.windows[0].reset_at, None);
    assert!(parse_opencode_usage(b"not json", 1).is_err());
}

#[tokio::test]
async fn fetch_usage_sends_a_bearer_get_and_a_401_is_unauthorized() {
    let transport = QueueTransport::new(vec![Ok(HttpResponse {
        status: 200,
        headers: Vec::new(),
        body: json!({"usage": {"rolling": {"status": "ok", "percent": 3}}})
            .to_string()
            .into_bytes(),
    })]);
    let adapter = OpenCodeGoAdapter::new(transport.clone() as Arc<dyn HttpTransport>, ROOT);
    let reading = adapter.fetch_usage(&account()).await.unwrap();
    assert_eq!(reading.windows.len(), 1);
    assert_eq!(reading.windows[0].used_percent, 3.0);

    let sent = transport.taken();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, HttpMethod::Get);
    assert_eq!(sent[0].url, "https://opencode.test/zen/go/v1/usage");
    assert_eq!(sent[0].redirect, RedirectMode::None);
    let bearer = format!("Bearer {KEY}");
    assert_eq!(
        sent[0].headers.get_ci("Authorization"),
        Some(bearer.as_str())
    );
    assert_eq!(sent[0].headers.get_ci("Accept"), Some("application/json"));

    let denied = QueueTransport::new(vec![Ok(HttpResponse {
        status: 401,
        headers: Vec::new(),
        body: Vec::new(),
    })]);
    let adapter = OpenCodeGoAdapter::new(denied as Arc<dyn HttpTransport>, ROOT);
    let err = adapter.fetch_usage(&account()).await.unwrap_err();
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 401,
            code: "usage_error".to_owned(),
            message: "usage endpoint returned status 401".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(
        adapter.classify_error(&err),
        ErrorClassification::Unauthorized
    );
}

#[tokio::test]
async fn refresh_refuses_the_key_permanently_and_oauth_is_not_offered() {
    let adapter = OpenCodeGoAdapter::new(
        QueueTransport::new(Vec::new()) as Arc<dyn HttpTransport>,
        OPENCODE_GO_DEFAULT_ROOT,
    );
    let err = adapter.refresh(&account()).await.unwrap_err();
    assert_eq!(
        err,
        VendorError::InvalidGrant {
            permanent: true,
            message: "OpenCode Go refused this key".to_owned(),
        }
    );
    assert_eq!(
        adapter.classify_error(&err),
        ErrorClassification::Quarantine {
            permanent: true,
            reason: "OpenCode Go refused this key".to_owned(),
        }
    );
    assert_eq!(adapter.vendor_id(), Vendor::OpenCodeGo);
    assert!(matches!(
        adapter
            .start_oauth(StartOAuthReq {
                redirect_uri: "http://localhost".to_owned(),
                state: "s".to_owned(),
            })
            .await,
        Err(VendorError::NotImplemented("start_oauth"))
    ));
}
