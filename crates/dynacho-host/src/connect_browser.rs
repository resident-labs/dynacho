use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::{get, post};
use tower::ServiceExt as _;

use crate::boot::DynachoHost;
use crate::connect_http::{ConnectAuthorizer, connect_auth_middleware};

pub(crate) fn routes(host: &DynachoHost, authorizer: Arc<ConnectAuthorizer>) -> Router {
    let browser_handlers =
        nacho_host_local::build_router(host.kernel.clone(), Arc::clone(&host.rpc));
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

async fn stock_browser_handler(State(handlers): State<Router>, mut request: Request) -> Response {
    *request.extensions_mut() = Default::default();
    match handlers.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}
