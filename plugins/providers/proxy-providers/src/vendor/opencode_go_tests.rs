use std::sync::{Arc, Mutex};

use futures_util::stream;
use nacho_kernel::BoxFuture;

use crate::http_client::{
    HttpClientError, HttpMethod, HttpRequest, HttpResponse, HttpStreamResponse, HttpTransport,
    RedirectMode,
};
use crate::store::{AccountRecord, AccountState, SecretString, TokenGrant, Vendor};
use crate::vendor::opencode_go::{OPENCODE_GO_DEFAULT_ROOT, OpenCodeGoAdapter};
use crate::vendor::{ErrorClassification, StartOAuthReq, VendorAdapter, VendorError};

pub(super) const KEY: &str = "fake-selected-key-not-a-secret";
pub(super) const ROOT: &str = "https://opencode.test/";

#[derive(Default)]
pub(super) struct FakeHttp {
    requests: Mutex<Vec<(bool, HttpRequest)>>,
    buffered: Mutex<Option<Result<HttpResponse, HttpClientError>>>,
    streamed: Mutex<Option<HttpStreamResponse>>,
}

impl FakeHttp {
    pub(super) fn buffered(result: Result<HttpResponse, HttpClientError>) -> Arc<Self> {
        Arc::new(Self {
            buffered: Mutex::new(Some(result)),
            ..Self::default()
        })
    }

    pub(super) fn streamed(result: HttpStreamResponse) -> Arc<Self> {
        Arc::new(Self {
            streamed: Mutex::new(Some(result)),
            ..Self::default()
        })
    }

    pub(super) fn request(&self, is_streamed: bool) -> HttpRequest {
        let requests = self.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, is_streamed);
        requests[0].1.clone()
    }
}

impl HttpTransport for FakeHttp {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, HttpClientError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push((false, request));
            let buffered = self.buffered.lock().unwrap().take();
            let streamed = self.streamed.lock().unwrap().take();
            match buffered {
                Some(result) => result,
                None => streamed.expect("unexpected HTTP request").collect().await,
            }
        })
    }

    fn send_stream(
        &self,
        request: HttpRequest,
    ) -> BoxFuture<'_, Result<HttpStreamResponse, HttpClientError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push((true, request));
            if let Some(response) = self.streamed.lock().unwrap().take() {
                return Ok(response);
            }
            let HttpResponse {
                status,
                headers,
                body,
            } = self
                .buffered
                .lock()
                .unwrap()
                .take()
                .expect("unexpected HTTP request")?;
            Ok(HttpStreamResponse {
                status,
                headers,
                body: Box::pin(stream::once(async move { Ok(body) })),
            })
        })
    }
}

pub(super) fn response(status: u16, body: &[u8]) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: body.to_vec(),
    }
}

pub(super) fn account() -> AccountRecord {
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

#[tokio::test]
async fn verify_key_sends_a_bearer_get_and_a_401_is_unauthorized() {
    let transport = FakeHttp::buffered(Ok(response(200, b"{}")));
    let adapter = OpenCodeGoAdapter::new(transport.clone(), ROOT);
    adapter.verify_key(&SecretString::new(KEY)).await.unwrap();

    let sent = transport.request(true);
    assert_eq!(sent.method, HttpMethod::Get);
    assert_eq!(sent.url, "https://opencode.test/zen/go/v1/usage");
    assert_eq!(sent.redirect, RedirectMode::None);
    let bearer = format!("Bearer {KEY}");
    assert_eq!(sent.headers.get_ci("Authorization"), Some(bearer.as_str()));
    assert_eq!(sent.headers.get_ci("Accept"), Some("application/json"));

    let denied = FakeHttp::buffered(Ok(response(401, b"")));
    let adapter = OpenCodeGoAdapter::new(denied, ROOT);
    let err = adapter
        .verify_key(&SecretString::new(KEY))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        VendorError::HttpStatus {
            status: 401,
            code: "key_verify_error".to_owned(),
            message: "key check returned status 401".to_owned(),
            retry_after_secs: None,
        }
    );
    assert_eq!(
        adapter.classify_error(&err),
        ErrorClassification::Unauthorized
    );
}

#[tokio::test]
async fn verify_key_reports_refusal_without_reading_the_body() {
    for status in [401, 403] {
        let transport = FakeHttp::streamed(HttpStreamResponse {
            status,
            headers: Vec::new(),
            body: Box::pin(stream::poll_fn(|_| panic!("key refusal body was polled"))),
        });
        let adapter = OpenCodeGoAdapter::new(transport, ROOT);
        let err = adapter
            .verify_key(&SecretString::new(KEY))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            VendorError::HttpStatus {
                status,
                code: "key_verify_error".to_owned(),
                message: format!("key check returned status {status}"),
                retry_after_secs: None,
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn verify_key_times_out_when_the_body_stalls() {
    use std::time::Duration;

    let transport = FakeHttp::streamed(HttpStreamResponse {
        status: 200,
        headers: Vec::new(),
        body: Box::pin(stream::pending()),
    });
    let adapter = OpenCodeGoAdapter::new(transport.clone(), ROOT);
    let started = tokio::time::Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(6),
        adapter.verify_key(&SecretString::new(KEY)),
    )
    .await
    .expect("key verification should return before the outer deadline")
    .unwrap_err();
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert_eq!(transport.request(true).method, HttpMethod::Get);
    assert_eq!(
        err,
        VendorError::Network("OpenCode Go key check timed out".to_owned())
    );
}

#[tokio::test]
async fn refresh_refuses_the_key_permanently_and_oauth_is_not_offered() {
    let adapter = OpenCodeGoAdapter::new(Arc::new(FakeHttp::default()), OPENCODE_GO_DEFAULT_ROOT);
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
