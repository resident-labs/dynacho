use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use tower::ServiceExt as _;

use crate::boot::DynachoHost;
use crate::connect_http::{ConnectAuthorizer, connect_auth_middleware};

#[cfg(test)]
#[path = "connect_browser_tests.rs"]
mod tests;

#[derive(Clone)]
struct AllowedStockPath(MatchedPath);

pub(crate) fn routes(host: &DynachoHost, authorizer: Arc<ConnectAuthorizer>) -> Router {
    let browser_handlers = guard_stock_routes(nacho_host_local::build_router(
        host.kernel.clone(),
        Arc::clone(&host.rpc),
    ));
    Router::new()
        .route("/ui", get(stock_browser_handler))
        .route("/ui/action", post(stock_browser_handler))
        .route("/files", post(stock_browser_handler))
        .route("/files/{id}", get(stock_browser_handler))
        .route_layer(middleware::from_fn_with_state(
            authorizer,
            connect_auth_middleware,
        ))
        .route("/web/{*path}", get(stock_browser_handler))
        .with_state(browser_handlers)
}

fn guard_stock_routes(router: Router) -> Router {
    router.layer(middleware::from_fn(require_allowed_stock_path))
}

async fn stock_browser_handler(
    State(handlers): State<Router>,
    allowed: MatchedPath,
    mut request: Request,
) -> Response {
    if request.method() == Method::HEAD {
        *request.method_mut() = Method::GET;
    }
    *request.extensions_mut() = Default::default();
    request.extensions_mut().insert(AllowedStockPath(allowed));
    match handlers.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

async fn require_allowed_stock_path(request: Request, next: Next) -> Response {
    let extensions = request.extensions();
    if let Some(allowed) = extensions.get::<AllowedStockPath>()
        && let Some(selected) = extensions.get::<MatchedPath>()
        && selected.as_str() == allowed.0.as_str()
    {
        return next.run(request).await;
    }
    StatusCode::NOT_FOUND.into_response()
}
