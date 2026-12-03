use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use dynacho_host::{DynachoHost, PluginsConfig, build_git_router_with_upstream};
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;

fn pkt(s: &str) -> Vec<u8> {
    let mut out = format!("{:04x}", s.len() + 4).into_bytes();
    out.extend_from_slice(s.as_bytes());
    out
}

#[tokio::test]
async fn git_router_refuses_owner_api_and_non_git_routes_with_404() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let app = build_git_router_with_upstream(Arc::clone(&host.owner), None);

    for (method, path) in [
        ("POST", "/owner/service/service.dyna_rooms/list_rooms"),
        ("GET", "/owner/app"),
        ("GET", "/sessions"),
        ("GET", "/git/acme/widget.git/info/refs?service=unknown"),
        ("GET", "/git/acme/widget.git/HEAD"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "path {path}");
    }
    host.shutdown().await;
}

#[tokio::test]
async fn git_router_requires_auth_and_rejects_bad_repo_paths() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let app = build_git_router_with_upstream(Arc::clone(&host.owner), None);

    let bad_path = Request::builder()
        .method("GET")
        .uri("/git/acme/widget/info/refs?service=git-upload-pack")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(bad_path).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let no_auth = Request::builder()
        .method("GET")
        .uri("/git/acme/widget.git/info/refs?service=git-upload-pack")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(no_auth).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().get(header::WWW_AUTHENTICATE).is_some());

    let bad_auth = Request::builder()
        .method("GET")
        .uri("/git/acme/widget.git/info/refs?service=git-upload-pack")
        .header(header::AUTHORIZATION, "Bearer invalid-token")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(bad_auth).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    host.shutdown().await;
}

#[tokio::test]
async fn git_router_rejects_compressed_receive_pack_and_bad_commands() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let upstream_router = Router::new()
        .route("/acme/widget.git/info/refs", get(|| async { "ok" }))
        .route("/acme/widget.git/git-receive-pack", post(|| async { "ok" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, upstream_router).await;
    });

    let app = build_git_router_with_upstream(
        Arc::clone(&host.owner),
        Some(format!("http://{addr}")),
    );
    let gzip_req = Request::builder()
        .method("POST")
        .uri("/git/acme/widget.git/git-receive-pack")
        .header(header::AUTHORIZATION, "Bearer some-token")
        .header(header::CONTENT_ENCODING, "gzip")
        .body(Body::from(pkt("0000")))
        .unwrap();
    let resp = app.clone().oneshot(gzip_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let bad_cmd = Request::builder()
        .method("POST")
        .uri("/git/acme/widget.git/git-receive-pack")
        .header(header::AUTHORIZATION, "Bearer some-token")
        .body(Body::from("not-a-pkt-line"))
        .unwrap();
    let resp = app.clone().oneshot(bad_cmd).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let _ = resp.into_body().collect().await;
    server.abort();
    host.shutdown().await;
}

#[path = "git_http/real_git.rs"]
mod real_git;
