use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;
use crate::http::{build_connect_router, build_router};

#[tokio::test]
async fn the_connect_listener_serves_the_sign_in_page_without_auth_and_never_cached() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let router = build_connect_router(&host);

    for uri in ["/connect", "/connect/"] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7421")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let headers = resp.headers().clone();
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Sign in with Resident Labs"));
        assert!(html.contains("/connect/v1/hello?nonce="));
        assert!(html.contains("/api/connect/session"));
    }
    host.shutdown().await;
}

#[tokio::test]
async fn the_connect_listener_serves_root_index_without_auth() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let connect_router = build_connect_router(&host);

    let root_resp = connect_router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/")
                .header(header::HOST, "127.0.0.1:7421")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::OK);
    let root_headers = root_resp.headers().clone();
    assert_eq!(root_headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(root_headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(root_headers[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(root_headers[header::X_FRAME_OPTIONS], "DENY");
    let root_body = root_resp.into_body().collect().await.unwrap().to_bytes();
    let root_html = String::from_utf8(root_body.to_vec()).unwrap();
    assert!(root_html.contains("./connect/transport.js"));
    assert!(root_html.contains("ConnectTransport"));

    let head_resp = connect_router
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/")
                .header(header::HOST, "127.0.0.1:7421")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head_resp.status(), StatusCode::OK);
    let head_body = head_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(head_body.is_empty());

    host.shutdown().await;
}

#[tokio::test]
async fn only_the_connect_listener_serves_transport_module() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();

    let js_resp = build_connect_router(&host)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/connect/transport.js")
                .header(header::HOST, "127.0.0.1:7421")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);
    let js_headers = js_resp.headers().clone();
    assert_eq!(
        js_headers[header::CONTENT_TYPE],
        "application/javascript; charset=utf-8"
    );
    assert_eq!(js_headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(js_headers[header::X_FRAME_OPTIONS], "DENY");
    let js_body = js_resp.into_body().collect().await.unwrap().to_bytes();
    let js_src = String::from_utf8(js_body.to_vec()).unwrap();
    assert!(js_src.contains("export class ConnectTransport"));
    assert!(js_src.contains("from \"./js/diagnosis_view.js\""));
    assert!(!js_src.contains("./connect_js/"));

    let main_resp = build_router(&host, None)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/connect/transport.js")
                .header(header::HOST, "127.0.0.1:7420")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(main_resp.status(), StatusCode::NOT_FOUND);

    host.shutdown().await;
}

#[tokio::test]
async fn only_the_connect_listener_serves_connect_js_modules() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let connect_router = build_connect_router(&host);
    let main_router = build_router(&host, None);

    for file in [
        "host_classification.js",
        "routes.js",
        "driver.js",
        "supervisor.js",
        "diagnosis.js",
        "diagnosis_view.js",
        "diagnosis_view_style.js",
    ] {
        let uri = format!("/connect/js/{file}");
        let req = Request::builder()
            .method(Method::GET)
            .uri(&uri)
            .header(header::HOST, "127.0.0.1:7421")
            .body(Body::empty())
            .unwrap();
        let resp = connect_router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "application/javascript; charset=utf-8"
        );
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(resp.headers()[header::X_FRAME_OPTIONS], "DENY");

        let main_req = Request::builder()
            .method(Method::GET)
            .uri(&uri)
            .header(header::HOST, "127.0.0.1:7420")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            main_router.clone().oneshot(main_req).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }

    let missing_req = Request::builder()
        .method(Method::GET)
        .uri("/connect/js/nope.js")
        .header(header::HOST, "127.0.0.1:7421")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        connect_router.oneshot(missing_req).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    host.shutdown().await;
}
