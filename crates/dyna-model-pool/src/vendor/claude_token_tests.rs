use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use nacho_kernel::BoxFuture;

use crate::http_client::{HttpClientError, HttpMethod, HttpRequest, HttpResponse, HttpTransport};
use crate::store::SecretString;
use crate::vendor::claude::{CLAUDE_OAUTH_CLIENT_ID, ClaudeAdapter};
use crate::vendor::{ExchangeOAuthReq, VendorAdapter, VendorError};

struct RecordingTransport {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<HttpResponse>>,
}

impl HttpTransport for RecordingTransport {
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
            .ok_or_else(|| HttpClientError::Transport("no response queued".to_owned()));
        Box::pin(async move { next })
    }
}

fn response(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: body.as_bytes().to_vec(),
    }
}

fn adapter(responses: Vec<HttpResponse>) -> (ClaudeAdapter, Arc<RecordingTransport>) {
    let transport = Arc::new(RecordingTransport {
        requests: Mutex::new(Vec::new()),
        responses: Mutex::new(responses.into_iter().collect()),
    });
    let adapter = ClaudeAdapter::with_endpoints(
        Arc::clone(&transport) as Arc<dyn HttpTransport>,
        "https://api.test",
        "https://platform.test/v1/oauth/token",
        "https://api.test/api/oauth/profile",
        "https://api.test/api/oauth/usage",
    );
    (adapter, transport)
}

fn exchange_req() -> ExchangeOAuthReq {
    ExchangeOAuthReq {
        code: SecretString::new("code-1"),
        redirect_uri: "http://localhost:54545/callback".to_owned(),
        pkce_verifier: SecretString::new("verifier-1"),
        state: "state-1".to_owned(),
    }
}

fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers.get_ci(name)
}

#[tokio::test]
async fn the_code_exchange_sends_claude_codes_body_with_the_state_then_reads_the_account() {
    let (adapter, transport) = adapter(vec![
        response(
            200,
            r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":3600}"#,
        ),
        response(
            200,
            r#"{"account":{"uuid":"u-1","email":"aria@example.com"}}"#,
        ),
        response(200, "{}"),
    ]);
    let res = adapter.exchange_oauth(exchange_req()).await.unwrap();
    assert_eq!(res.identity, "aria@example.com");
    let sent = transport.requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 3);
    let token = &sent[0];
    assert_eq!(token.method, HttpMethod::Post);
    assert_eq!(token.url, "https://platform.test/v1/oauth/token");
    let expected = format!(
        r#"{{"grant_type":"authorization_code","code":"code-1","redirect_uri":"http://localhost:54545/callback","client_id":"{CLAUDE_OAUTH_CLIENT_ID}","code_verifier":"verifier-1","state":"state-1"}}"#
    );
    assert_eq!(String::from_utf8(token.body.clone()).unwrap(), expected);
    assert_eq!(header(token, "Content-Type"), Some("application/json"));
    assert_eq!(
        header(token, "Accept"),
        Some("application/json, text/plain, */*")
    );
    assert_eq!(header(token, "User-Agent"), Some("axios/1.15.2"));
    assert_eq!(
        header(token, "Accept-Encoding"),
        Some("gzip, compress, deflate, br")
    );
    assert_eq!(header(token, "Connection"), Some("close"));
    assert_eq!(sent[1].url, "https://api.test/api/oauth/profile");
    assert_eq!(header(&sent[1], "Authorization"), Some("Bearer at-1"));
    assert_eq!(header(&sent[1], "anthropic-beta"), None);
    assert_eq!(header(&sent[1], "Cache-Control"), Some("no-cache"));
    assert_eq!(sent[2].url, "https://api.test/api/oauth/claude_cli/roles");
}

#[tokio::test]
async fn a_refused_exchange_reports_the_status_and_the_vendors_error_code() {
    let (adapter, _transport) = adapter(vec![response(
        400,
        r#"{"error":"invalid_request","error_description":"Invalid request format"}"#,
    )]);
    let Err(VendorError::HttpStatus {
        status,
        code,
        message,
        ..
    }) = adapter.exchange_oauth(exchange_req()).await
    else {
        panic!("expected an http status error");
    };
    assert_eq!(status, 400);
    assert_eq!(code, "invalid_request");
    assert_eq!(message, "Invalid request format");
}
