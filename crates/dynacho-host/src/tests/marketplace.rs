use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use dyna_marketplace::{DynaMarketplacePlugin, SERVICE};
use http_body_util::BodyExt;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;
use crate::http::build_router;

#[tokio::test]
async fn served_browser_dispatch_cannot_install_or_change_repositories() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    assert!(matches!(
        host.kernel
            .call_service(services::PLUGIN_REPOS, "get_state", Payload::empty())
            .await,
        Err(KernelError::ServiceNotFound(service)) if service == services::PLUGIN_REPOS
    ));
    let router = build_router(&host, None);
    for (service, expected_error) in [
        (services::PLUGIN_REPOS, "service.plugin_repos"),
        (SERVICE, "unknown_method"),
    ] {
        for action in ["install_plugin", "refresh_repos", "add_repo"] {
            let body = json!({
                "surface_id": "plugins",
                "plugin_id": "dyna.ui",
                "service": service,
                "action_id": action,
                "payload": {"id": "plugin.example", "url": "https://example.invalid"}
            });
            let response = router
                .clone()
                .oneshot(
                    Request::post("/ui/action")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                response.status().is_server_error() || response.status() == StatusCode::NOT_FOUND
            );
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let response: Value = serde_json::from_slice(&bytes).unwrap();
            let error = response["error"].as_str().unwrap();
            assert!(
                error.contains(expected_error),
                "{service}/{action}: {error}"
            );
        }
    }
    host.shutdown().await;
}

#[derive(Default)]
struct CatalogHttp {
    calls: AtomicUsize,
}

impl PluginInstance for CatalogHttp {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.catalog-http".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::HTTP.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::HTTP)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!((service, method), (services::HTTP, "request"));
            let request: HttpRequest = input.parse_json()?;
            assert_eq!(request.method, "GET");
            assert_eq!(request.url, "https://repo.nachoapp.dev/index.json");
            assert!(!request.headers.contains_key("authorization"));
            self.calls.fetch_add(1, Ordering::Relaxed);
            Payload::json(&HttpResponse {
                status: 503,
                headers: Default::default(),
                body: String::new(),
            })
        })
    }
}

#[tokio::test]
async fn only_explicit_refresh_fetches_the_fixed_public_catalog() {
    let kernel = Kernel::new();
    let http = Arc::new(CatalogHttp::default());
    kernel
        .register_plugin(http.clone(), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(DynaMarketplacePlugin::default()), Payload::empty())
        .await
        .unwrap();
    for (method, payload) in [
        ("get_state", json!({})),
        ("install_plugin", json!({"plugin_id": "plugin.example"})),
        ("refresh", json!({"url": "https://example.invalid"})),
        ("refresh", json!({"token": "ignored"})),
    ] {
        assert!(
            kernel
                .call_service(SERVICE, method, Payload::json(&payload).unwrap())
                .await
                .is_err()
        );
    }
    assert_eq!(http.calls.load(Ordering::Relaxed), 0);
    let result = kernel
        .call_service(SERVICE, "refresh", Payload::json(&json!({})).unwrap())
        .await;
    assert!(matches!(result, Err(KernelError::Plugin { code, .. }) if code == "http_status"));
    assert_eq!(http.calls.load(Ordering::Relaxed), 1);
}
