use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;
use crate::http::build_router;

const TOKEN: &str = "launcher-secret";
const APP: &[u8] = b"#!/bin/sh\necho dynacho app\n";

#[tokio::test]
async fn the_owner_routes_serve_the_app_beside_the_host_and_its_sha256() {
    let (host, router, dir) = host_with_app("with-app", APP).await;

    let (status, digest) = get_owner(&router, "/owner/app.sha256").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        String::from_utf8(digest).unwrap(),
        format!("{:x}", Sha256::digest(APP))
    );

    let (status, bytes) = get_owner(&router, "/owner/app").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, APP);

    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/owner/app")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn without_an_app_beside_the_host_the_routes_answer_404() {
    let (mut host, _router, dir) = host_with_app("without-app", APP).await;
    host.app_path = None;
    let router = build_router(&host, Some(TOKEN.to_owned()));

    let (status, body) = get_owner(&router, "/owner/app").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.starts_with(b"{\"error\":\"app_missing\"}"), "{body:?}");
    let (status, _) = get_owner(&router, "/owner/app.sha256").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn host_with_app(name: &str, app: &[u8]) -> (DynachoHost, axum::Router, PathBuf) {
    let dir = std::env::temp_dir().join(format!("dynacho-launcher-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("nacho-app");
    std::fs::write(&path, app).unwrap();
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let mut host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    host.app_path = Some(path);
    let router = build_router(&host, Some(TOKEN.to_owned()));
    (host, router, dir)
}

async fn get_owner(router: &axum::Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}
