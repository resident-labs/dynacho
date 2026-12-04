#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, header};
use axum::routing::post;
use axum::{Json, Router};
use dyna_accounts_contracts::{ACCOUNTS_SERVICE, AccountState, UPSERT_ACCOUNT, UpsertAccountReq};
use dyna_proxy_providers::{SERVICE_NAME, store::NAMESPACE};
use dynacho_host::{DynachoHost, HostFileConfig, ResolvedConfig, ServeArgs};
use nacho_contracts::{llm::CompleteRes, services};
use nacho_host_local::SqliteStoragePlugin;
use nacho_kernel::{Kernel, Payload};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;

const CODEX_ACCOUNT: &str = "test-codex";
const OPENCODE_ACCOUNT: &str = "test-opencode";
const CODEX_TOKEN: &str = "local-codex-fixture";
const OPENCODE_TOKEN: &str = "local-opencode-fixture";
const PROMPT: &str = "Check the booted provider route";

#[tokio::test]
async fn booted_model_pool_completes_through_codex_and_opencode_go() {
    let upstream = Router::new()
        .route("/codex/responses", post(codex_response))
        .route(
            "/inference/go/openai/v1/chat/completions",
            post(opencode_response),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let data = tempfile::tempdir().unwrap();
    let mut file = HostFileConfig::default();
    file.plugins.connect.no_tunnel = true;
    file.plugins.model_pool.opencode_go_root = Some(base.clone());
    let args = ServeArgs {
        data_dir: Some(data.path().to_owned()),
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, file, None).unwrap();
    seed_grants(&config.nacho_db_path).await;
    let host = DynachoHost::boot(&config).await.unwrap();

    for (provider, id, model, endpoint, expected) in [
        (
            "openai",
            CODEX_ACCOUNT,
            "gpt-5.5",
            Some(format!("{base}/codex")),
            "from local Codex",
        ),
        (
            "opencode-go",
            OPENCODE_ACCOUNT,
            "glm-5.3",
            None,
            "from local OpenCode Go",
        ),
    ] {
        // Credentials were loaded at mount; add account metadata after boot so
        // this inference test does not trigger external usage lookups at startup.
        let account = UpsertAccountReq {
            id: id.to_owned(),
            provider_id: provider.to_owned(),
            label: id.to_owned(),
            identity: id.to_owned(),
            state: AccountState::Active,
            reason: None,
        };
        host.kernel
            .call_service(
                ACCOUNTS_SERVICE,
                UPSERT_ACCOUNT,
                Payload::json(&account).unwrap(),
            )
            .await
            .unwrap();
        let req = Payload::json(&json!({
            "config": { "provider": provider, "account_id": id, "model": model, "base_url": endpoint },
            "messages": [{ "role": "user", "content": PROMPT }]
        }))
        .unwrap();
        let res: CompleteRes = timeout(
            Duration::from_secs(10),
            host.kernel.call_service(SERVICE_NAME, "complete", req),
        )
        .await
        .expect("local completion timed out")
        .unwrap_or_else(|err| panic!("mounted {provider} completion failed: {err}"))
        .parse_json()
        .unwrap();
        assert_eq!(res.content, expected, "{provider}");
        assert_eq!(res.finish_reason, "stop", "{provider}");
    }

    host.shutdown().await;
    server.abort();
}

async fn seed_grants(path: &Path) {
    // Seed the normal persisted grant format without an OAuth exchange or
    // replacing the model pool (or any of its adapters) in the host under test.
    let seed = Kernel::new();
    seed.register_plugin(
        Arc::new(SqliteStoragePlugin::open(path).unwrap()),
        Payload::empty(),
    )
    .await
    .unwrap();
    for (id, token) in [
        (CODEX_ACCOUNT, CODEX_TOKEN),
        (OPENCODE_ACCOUNT, OPENCODE_TOKEN),
    ] {
        let req = Payload::json(&json!({
            "namespace": NAMESPACE,
            "key": format!("grant:{id}"),
            "value": { "access_token": token, "refresh_token": "", "expires_at": i64::MAX }
        }))
        .unwrap();
        seed.call_service(services::STORAGE, "kv_put", req)
            .await
            .unwrap();
    }
}

async fn codex_response(headers: HeaderMap, Json(req): Json<Value>) -> (HeaderMap, String) {
    assert_eq!(
        headers[header::AUTHORIZATION].to_str().unwrap(),
        format!("Bearer {CODEX_TOKEN}")
    );
    assert_eq!(req["model"], "gpt-5.5");
    assert_eq!(req["input"][0]["content"][0]["text"], PROMPT);
    assert_eq!(req["stream"], true);
    let completed = json!({
        "type": "response.completed",
        "response": {
            "status": "completed",
            "output": [{ "id": "msg_local", "type": "message", "content": [
                { "type": "output_text", "text": "from local Codex" }
            ] }]
        }
    });
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    (headers, format!("data: {completed}\n\n"))
}

async fn opencode_response(headers: HeaderMap, Json(req): Json<Value>) -> Json<Value> {
    assert_eq!(
        headers[header::AUTHORIZATION].to_str().unwrap(),
        format!("Bearer {OPENCODE_TOKEN}")
    );
    assert_eq!(req["model"], "glm-5.3");
    assert_eq!(req["messages"][0]["content"], PROMPT);
    Json(json!({ "choices": [{
        "message": { "role": "assistant", "content": "from local OpenCode Go" },
        "finish_reason": "stop"
    }] }))
}
