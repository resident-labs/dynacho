use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;
use crate::http::build_connect_router;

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
