use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;
use crate::http::{OFFICE_CSP, build_connect_router, build_router};

#[tokio::test]
async fn office_html_serves_without_auth_and_with_strict_csp() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();

    for router in [
        build_router(&host, Some("secret-token".to_owned())),
        build_connect_router(&host),
    ] {
        let req = Request::builder()
            .uri("/dyna/office.html")
            .body(Body::empty())
            .unwrap();
        let res = router.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8"),
        );
        assert_eq!(
            res.headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff"),
        );
        assert_eq!(
            res.headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some(OFFICE_CSP),
        );
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let html = std::str::from_utf8(&bytes).unwrap();
        assert!(html.contains("office:ready"));
    }

    host.shutdown().await;
}
