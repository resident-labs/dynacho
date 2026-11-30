use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::github::{GitHubClient, GitHubError, HttpRequest, HttpResponse, HttpTransport};
use crate::tests::harness::{FakeClock, REPO};
use crate::traits::{BoxFuture, Clock};
use crate::types::LEASE_VARIABLE;

struct FnTransport<F>(F);

impl<F> HttpTransport for FnTransport<F>
where
    F: Fn(HttpRequest) -> HttpResponse + Send + Sync,
{
    fn send<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, String>> {
        Box::pin(async move { Ok((self.0)(req)) })
    }
}

fn make_client<F>(handler: F) -> (GitHubClient<FnTransport<F>>, Arc<FakeClock>)
where
    F: Fn(HttpRequest) -> HttpResponse + Send + Sync,
{
    let clock = Arc::new(FakeClock::new(1_000_000));
    let client = GitHubClient::new(
        "token",
        FnTransport(handler),
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    (client, clock)
}

#[tokio::test]
async fn failures_never_echo_the_token() {
    let (client, _) = make_client(|_| HttpResponse {
        status: 403,
        headers: BTreeMap::new(),
        body: br#"{"message":"bad token"}"#.to_vec(),
    });
    let err = client.renew_lease(REPO, 1).await.unwrap_err().to_string();
    assert!(!err.contains("token"));
    assert!(err.contains("bad ***"), "{err}");
}

#[tokio::test]
async fn delete_runner_treats_gone_as_done() {
    let seen = Arc::new(Mutex::new(String::new()));
    let seen_c = Arc::clone(&seen);
    let (client, _) = make_client(move |req| {
        *seen_c.lock().unwrap() = format!("{} {}", req.method, req.path);
        HttpResponse {
            status: 404,
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    });
    client.delete_runner(REPO, 7).await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        "DELETE /repos/owner/repo/actions/runners/7"
    );
}

#[tokio::test]
async fn list_runners_sends_the_last_etag() {
    let calls = Arc::new(Mutex::new(0usize));
    let calls_c = Arc::clone(&calls);
    let (client, _) = make_client(move |req| {
        assert_eq!(req.path, "/repos/owner/repo/actions/runners");
        assert_eq!(req.query, "per_page=100");
        let mut n = calls_c.lock().unwrap();
        *n += 1;
        if *n == 2 {
            assert_eq!(req.headers.get("If-None-Match").map(String::as_str), Some("\"v1\""));
            return HttpResponse {
                status: 304,
                headers: BTreeMap::new(),
                body: Vec::new(),
            };
        }
        let mut headers = BTreeMap::new();
        headers.insert("ETag".to_owned(), "\"v1\"".to_owned());
        HttpResponse {
            status: 200,
            headers,
            body: br#"{"runners":[{"id":1,"name":"dyna-ci-a","status":"offline","busy":false}]}"#
                .to_vec(),
        }
    });
    for _ in 0..2 {
        let runners = client.list_runners(REPO).await.unwrap();
        assert_eq!(runners.len(), 1);
        assert_eq!(runners[0].name, "dyna-ci-a");
    }
}

#[tokio::test]
async fn renew_lease_creates_a_missing_variable() {
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let value = Arc::new(Mutex::new(String::new()));
    let methods_c = Arc::clone(&methods);
    let value_c = Arc::clone(&value);
    let (client, _) = make_client(move |req| {
        methods_c
            .lock()
            .unwrap()
            .push(format!("{} {}", req.method, req.path));
        if req.method == "PATCH" {
            return HttpResponse {
                status: 404,
                headers: BTreeMap::new(),
                body: Vec::new(),
            };
        }
        let body: Value = serde_json::from_slice(req.body.as_deref().unwrap()).unwrap();
        *value_c.lock().unwrap() = body["value"].as_str().unwrap().to_owned();
        HttpResponse {
            status: 201,
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    });
    client.renew_lease(REPO, 2_000_000).await.unwrap();
    assert_eq!(
        *methods.lock().unwrap(),
        vec![
            format!("PATCH /repos/owner/repo/actions/variables/{LEASE_VARIABLE}"),
            "POST /repos/owner/repo/actions/variables".to_owned(),
        ]
    );
    assert_eq!(*value.lock().unwrap(), "2000000");
}

#[tokio::test]
async fn low_quota_pauses_at_least_ten_minutes() {
    let calls = Arc::new(Mutex::new(0usize));
    let calls_c = Arc::clone(&calls);
    let (client, clock) = make_client(move |_| {
        *calls_c.lock().unwrap() += 1;
        let mut headers = BTreeMap::new();
        headers.insert("X-RateLimit-Limit".to_owned(), "5000".to_owned());
        headers.insert("X-RateLimit-Remaining".to_owned(), "999".to_owned());
        headers.insert("X-RateLimit-Reset".to_owned(), "1000060".to_owned());
        HttpResponse {
            status: 200,
            headers,
            body: Vec::new(),
        }
    });
    assert!(!matches!(
        client.list_runners(REPO).await,
        Err(GitHubError::Paused)
    ));
    assert_eq!(client.list_runners(REPO).await, Err(GitHubError::Paused));
    clock.advance(9 * 60);
    assert_eq!(client.renew_lease(REPO, 1).await, Err(GitHubError::Paused));
    assert_eq!(*calls.lock().unwrap(), 1);
    clock.advance(60);
    let _ = client.list_runners(REPO).await;
    assert_eq!(*calls.lock().unwrap(), 2);
}

#[tokio::test]
async fn retry_after_pauses_for_as_long_as_github_asks() {
    let (client, clock) = make_client(|_| {
        let mut headers = BTreeMap::new();
        headers.insert("Retry-After".to_owned(), "60".to_owned());
        HttpResponse {
            status: 429,
            headers,
            body: Vec::new(),
        }
    });
    assert!(client.delete_runner(REPO, 1).await.is_err());
    assert_eq!(client.delete_runner(REPO, 1).await, Err(GitHubError::Paused));
    clock.advance(60);
    assert!(!matches!(
        client.delete_runner(REPO, 1).await,
        Err(GitHubError::Paused)
    ));
}
