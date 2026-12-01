use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;

const PAGE: &str = include_str!("connect_page.html");
const INDEX_HTML: &str = include_str!("connect_index.html");
const TRANSPORT_JS: &str = include_str!("connect_transport.js");
const HOST_CLASSIFICATION_JS: &str = include_str!("connect_js/host_classification.js");
const ROUTES_JS: &str = include_str!("connect_js/routes.js");
const DRIVER_JS: &str = include_str!("connect_js/driver.js");
const SUPERVISOR_JS: &str = include_str!("connect_js/supervisor.js");
const DIAGNOSIS_JS: &str = include_str!("connect_js/diagnosis.js");
const DIAGNOSIS_VIEW_JS: &str = include_str!("connect_js/diagnosis_view.js");
const DIAGNOSIS_VIEW_STYLE_JS: &str = include_str!("connect_js/diagnosis_view_style.js");

pub(crate) fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/connect", get(page))
        .route("/connect/", get(page))
        .route("/connect/transport.js", get(transport_js))
        .route("/connect/js/{file}", get(connect_js_file))
}

pub(crate) async fn index_middleware(request: Request, next: Next) -> Response {
    if request.uri().path() == "/" && matches!(*request.method(), Method::GET | Method::HEAD) {
        return index_response(*request.method() == Method::HEAD);
    }
    next.run(request).await
}

fn index_response(head_only: bool) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ];
    if head_only {
        (headers, Body::empty()).into_response()
    } else {
        (headers, INDEX_HTML).into_response()
    }
}

async fn transport_js() -> Response {
    js_response(TRANSPORT_JS.replace("./connect_js/", "./js/"))
}

async fn connect_js_file(Path(file): Path<String>) -> Response {
    let body = match file.as_str() {
        "host_classification.js" => HOST_CLASSIFICATION_JS,
        "routes.js" => ROUTES_JS,
        "driver.js" => DRIVER_JS,
        "supervisor.js" => SUPERVISOR_JS,
        "diagnosis.js" => DIAGNOSIS_JS,
        "diagnosis_view.js" => DIAGNOSIS_VIEW_JS,
        "diagnosis_view_style.js" => DIAGNOSIS_VIEW_STYLE_JS,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    js_response(body)
}

fn js_response(body: impl IntoResponse) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        body,
    )
        .into_response()
}

async fn page() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
            ),
        ],
        PAGE,
    )
}
