use std::collections::BTreeMap;

use nacho_contracts::http::HttpResponse;
use serde_json::json;

use crate::host::Host;
use crate::tests::gate::{api_call, recorder, rig};

fn get(path: &str) -> serde_json::Value {
    json!({ "method": "GET", "path": path })
}

fn serve(host: &crate::tests::mock_host::MockHost) {
    host.set_http_hook(std::sync::Arc::new(|req| {
        let (status, headers, body) = match req.url.as_str() {
            "https://api.github.com/repos/acme/secret" => (200, BTreeMap::new(), r#"{"private":true}"#.to_owned()),
            "https://api.github.com/repos/owner/other" => (200, BTreeMap::new(), r#"{"private":false}"#.to_owned()),
            "https://api.github.com/repos/acme/open" => (200, BTreeMap::new(), r#"{"private":false}"#.to_owned()),
            u if u.starts_with("https://api.github.com/repos/owner/repo/issues") => {
                let mut headers = BTreeMap::new();
                headers.insert(
                    "Link".to_owned(),
                    r#"<https://api.github.com/repos/owner/repo/issues?page=2>; rel="next", <https://api.github.com/x?page=9>; rel="last""#.to_owned(),
                );
                let pad = "a".repeat(200_000);
                (200, headers, format!(r#"{{"user":{{"login":"alice"}},"pad":"{pad}"}}"#))
            }
            _ => (200, BTreeMap::new(), r#"{"ok":true}"#.to_owned()),
        };
        Some(HttpResponse { status, headers, body })
    }));
}

#[tokio::test]
async fn a_room_read_runs_at_once_wrapped_capped_with_the_next_page() {
    let (state, host) = rig().await;
    serve(&host);
    let out = api_call(
        (&state, &host),
        ("worker", "room1"),
        get("/repos/owner/repo/issues"),
    )
    .await
    .unwrap();
    let body = out["body"].as_str().unwrap();
    assert!(body.starts_with("<outside source=\"github\" author=\"@alice\">"));
    assert!(body.len() < 105 * 1024);
    assert!(out["note"].as_str().unwrap().contains("100 KB"));
    assert_eq!(
        out["next"],
        "https://api.github.com/repos/owner/repo/issues?page=2"
    );
    assert!(host.submitted_ops().is_empty());
}

#[tokio::test]
async fn a_low_quota_answers_github_quota_before_any_request() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    let h: std::sync::Arc<dyn Host> = host.clone();
    state
        .client(h)
        .1
        .note_rest_quota(5000, 0, host.now_ms() + 3_600_000);
    let err = api_call(
        (&state, &host),
        ("worker", "room1"),
        get("/repos/owner/repo/issues"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "github_quota");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn other_repositories_are_readable_only_when_public() {
    let (state, host) = rig().await;
    serve(&host);
    let private = api_call(
        (&state, &host),
        ("worker", "room1"),
        get("/repos/acme/secret/issues"),
    )
    .await
    .unwrap_err();
    assert_eq!(private.code, "forbidden");
    let other_room = api_call(
        (&state, &host),
        ("root1", "room1"),
        get("/repos/owner/other"),
    )
    .await;
    assert!(
        other_room.is_ok(),
        "owner/other answers private:false in the default mock"
    );
    let public = api_call(
        (&state, &host),
        ("worker", "room1"),
        get("/repos/acme/open/issues"),
    )
    .await
    .unwrap();
    assert_eq!(public["status"], 200);
}

#[tokio::test]
async fn search_and_user_reads_are_for_root_and_recorded() {
    let (state, host) = rig().await;
    let seen = recorder(&host);
    for path in [
        "/search/issues",
        "/user",
        "/gists",
        "/notifications",
        "/graphql",
    ] {
        let err = api_call((&state, &host), ("worker", "room1"), get(path))
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "{path}");
    }
    assert!(seen.lock().unwrap().is_empty());
    let out = api_call((&state, &host), ("root1", "room1"), get("/search/issues"))
        .await
        .unwrap();
    assert_eq!(out["status"], 200);
    let ops = host.submitted_ops();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0]["kind"], "github.read-other");
    assert_eq!(
        seen.lock().unwrap()[0].1,
        "https://api.github.com/search/issues"
    );
}

const JOB_LOG: &str = "/repos/owner/repo/actions/jobs/42/logs";

fn serve_log(host: &crate::tests::mock_host::MockHost) {
    let log = format!(
        "start{}é{}finish",
        "a".repeat(100 * 1024 - 6),
        "b".repeat(110 * 1024)
    );
    host.set_http_hook(std::sync::Arc::new(move |req| {
        Some(HttpResponse {
            status: if req.url == format!("https://api.github.com{JOB_LOG}") {
                200
            } else {
                400
            },
            headers: BTreeMap::new(),
            body: log.clone(),
        })
    }));
}

#[tokio::test]
async fn job_log_offsets_advance_at_utf8_boundaries() {
    let (state, host) = rig().await;
    serve_log(&host);
    let first = api_call((&state, &host), ("worker", "room1"), get(JOB_LOG))
        .await
        .unwrap();
    assert_eq!(first["next_offset"], 100 * 1024 - 1);
    let second = api_call(
        (&state, &host),
        ("worker", "room1"),
        json!({
            "method": "GET", "path": JOB_LOG, "query": { "offset": first["next_offset"] }
        }),
    )
    .await
    .unwrap();
    assert!(second["body"].as_str().unwrap().contains(">\nébbb"));
    assert_eq!(second["next_offset"], 200 * 1024 - 1);
}

#[tokio::test]
async fn job_log_tail_can_be_read_directly() {
    let (state, host) = rig().await;
    serve_log(&host);
    let tail = api_call(
        (&state, &host),
        ("worker", "room1"),
        json!({
            "method": "GET", "path": JOB_LOG, "query": { "tail": true }
        }),
    )
    .await
    .unwrap();
    let body = tail["body"].as_str().unwrap();
    assert!(body.ends_with("finish\n</outside>"));
    assert!(!body.contains("start"));
    assert!(body.len() < 101 * 1024);
    assert!(tail["next_offset"].is_null());
}
