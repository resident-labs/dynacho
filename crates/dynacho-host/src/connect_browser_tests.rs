use std::error::Error;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request};
use axum::http::{Method, StatusCode};
use axum::routing::get;
use tower::ServiceExt as _;

use super::{guard_stock_routes, stock_browser_handler};

#[tokio::test]
async fn stock_reentry_accepts_only_the_matching_browser_route() -> Result<(), Box<dyn Error>> {
    let stock = guard_stock_routes(
        Router::new()
            .route(
                "/web/{*path}",
                get(|Path(path): Path<String>| async move { path })
                    .head(|| async { StatusCode::IM_A_TEAPOT }),
            )
            .route("/web/internal", get(|| async { StatusCode::IM_A_TEAPOT }))
            .fallback(|| async { StatusCode::IM_A_TEAPOT }),
    );
    let browser = Router::new()
        .route("/web/{*path}", get(stock_browser_handler))
        .route("/no-stock-route", get(stock_browser_handler))
        .with_state(stock);

    for (method, path, status, body) in [
        (
            Method::GET,
            "/web/assets/app.js",
            StatusCode::OK,
            "assets/app.js",
        ),
        (Method::HEAD, "/web/assets/app.js", StatusCode::OK, ""),
        (Method::GET, "/web/internal", StatusCode::NOT_FOUND, ""),
        (Method::GET, "/no-stock-route", StatusCode::NOT_FOUND, ""),
        (
            Method::POST,
            "/web/assets/app.js",
            StatusCode::METHOD_NOT_ALLOWED,
            "",
        ),
    ] {
        let response = browser
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(
            to_bytes(response.into_body(), 100).await?.as_ref(),
            body.as_bytes()
        );
    }
    Ok(())
}
