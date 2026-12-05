use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use nacho_kernel::Payload;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt as _;

use super::{build_box_router, build_connect_router, build_router};
use crate::boot::DynachoHost;
use crate::config::{HostFileConfig, ResolvedConfig, ServeArgs};

const SERVICE: &str = dyna_acp_providers::SERVICE;
const BOXED_URL: &str = "http://127.0.0.1:7789";
const RUN_PATH: &str = "/mcp/boxed/s1/r1";
const BEARER: &str = "synthetic-boxed-bearer";

#[cfg(target_os = "linux")]
#[path = "http_boxed_mounted_tests.rs"]
mod mounted;

async fn post(router: &Router, path: &str, bearer: &str, body: Value) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {bearer}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn boot_boxed_host() -> (tempfile::TempDir, DynachoHost) {
    let data = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(data.path().to_owned()),
        no_tunnel: true,
        ..ServeArgs::default()
    };
    let mut file = HostFileConfig::default();
    file.host.git_bind = Some("127.0.0.1:7789".to_owned());
    file.plugins.agent_cli.boxed_mcp_base_url = Some(BOXED_URL.to_owned());
    let config = ResolvedConfig::resolve(&args, file, None).unwrap();
    let host = DynachoHost::boot(&config).await.unwrap();
    (data, host)
}

fn grant_request(bearer: &str) -> Value {
    json!({
        "session_id": "s1", "run_id": "r1", "ttl_ms": 10_000,
        "bearer_sha256": format!("{:x}", Sha256::digest(bearer)), "excluded_tools": ["code_exec", "run_command"],
    })
}

async fn issue_grant(host: &DynachoHost, bearer: &str) -> Value {
    host.kernel
        .call_service(
            SERVICE,
            "issue_boxed_run",
            Payload::json(&grant_request(bearer)).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn boxed_mcp_uses_only_the_box_listener_and_never_accepts_browser_control() {
    let (_data, host) = boot_boxed_host().await;
    let public = build_router(&host, Some("owner-token".to_owned()));
    let browser = build_connect_router(&host);
    let boxed = build_box_router(&host);

    assert_eq!(
        issue_grant(&host, BEARER).await,
        json!({"url": format!("{BOXED_URL}{RUN_PATH}")})
    );
    for prefix in ["/owner/service", "/sessions/s1/service"] {
        for method in [
            "issue_boxed_run",
            "revoke_boxed_run",
            "%72evoke_boxed_run",
            "boxed_tool_exclusions",
            "%62oxed_tool_exclusions",
        ] {
            let path = format!("{prefix}/{SERVICE}/{method}");
            assert_eq!(
                post(&public, &path, "owner-token", grant_request(BEARER))
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    let ping = json!({"jsonrpc": "2.0", "id": 7, "method": "ping"});
    for router in [public, browser] {
        assert_eq!(
            post(&router, RUN_PATH, "owner-token", ping.clone())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let response = post(&boxed, RUN_PATH, BEARER, ping).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["result"],
        json!({})
    );
    host.shutdown().await;
}

#[tokio::test]
async fn boxed_mcp_uses_the_current_plugin_mount_without_rebuilding_the_router() {
    let (_data, host) = boot_boxed_host().await;
    let boxed = build_box_router(&host);
    let ping = json!({"jsonrpc": "2.0", "id": 7, "method": "ping"});
    let id = dyna_acp_providers::ID;
    let next_bearer = "synthetic-boxed-bearer-after-enable";

    issue_grant(&host, BEARER).await;
    assert_eq!(
        post(&boxed, RUN_PATH, BEARER, ping.clone()).await.status(),
        StatusCode::OK
    );
    host.kernel.disable(id).await.unwrap();
    assert_eq!(
        post(&boxed, RUN_PATH, BEARER, ping.clone()).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    host.kernel.enable(id).await.unwrap();
    assert_eq!(
        post(&boxed, RUN_PATH, BEARER, ping.clone()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    issue_grant(&host, next_bearer).await;
    assert_eq!(
        post(&boxed, RUN_PATH, BEARER, ping.clone()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&boxed, RUN_PATH, next_bearer, ping).await.status(),
        StatusCode::OK
    );
    host.shutdown().await;
}

#[tokio::test]
async fn sandbox_mcp_bind_failure_fails_only_acp_plugin_and_keeps_rooms_up() {
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_addr = occupied.local_addr().unwrap().to_string();
    for bind_addr in [occupied_addr, "0.0.0.0:0".to_owned()] {
        let mut plugins = crate::config::PluginsConfig::default();
        plugins.agent_cli.bind_addr = Some(bind_addr.clone());
        let host = DynachoHost::boot_in_memory(&plugins, true)
            .await
            .unwrap_or_else(|err| panic!("host boot must survive ACP bind failure ({bind_addr}): {err}"));
        let acp_res = host
            .kernel
            .call_service(
                dyna_acp_providers::SERVICE,
                "boxed_tools_available",
                Payload::empty(),
            )
            .await;
        assert!(
            matches!(
                acp_res,
                Err(nacho_kernel::KernelError::ServiceNotFound(ref svc))
                    if svc == dyna_acp_providers::SERVICE
            ),
            "dyna.acp-agent must not provide its service after bind failure ({bind_addr}), got: {acp_res:?}"
        );
        host.kernel
            .call_service("service.dyna_rooms", "list_rooms", Payload::empty())
            .await
            .expect("Rooms must still be available when ACP bind fails");
        host.shutdown().await;
    }
    drop(occupied);
}
