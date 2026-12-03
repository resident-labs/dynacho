use std::collections::BTreeSet;

use axum::Router;
use axum::routing::get;
use nacho_contracts::runtime::SetThreadSandboxReq;
use nacho_contracts::services;
use nacho_contracts::storage::KvPutReq;
use nacho_contracts::tools::ListToolsRes;
use nacho_kernel::Payload;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::*;

const ALLOWED_SESSION_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "list_files",
    "search_files",
    "run_command",
    "code_exec",
    "job",
    "post",
    "session",
    "pr",
    "issue",
    "github",
    "op",
    "profile",
    "skill",
    "model_usage",
];

fn allowed_set() -> BTreeSet<&'static str> {
    ALLOWED_SESSION_TOOLS.iter().copied().collect()
}

fn mock_cf_worker_tools() -> Value {
    let names = [
        "read_file",
        "write_file",
        "edit_file",
        "list_files",
        "search_files",
        "run_command",
        "code_exec",
        "swarm_post",
        "list_threads",
        "delegate_task",
        "launch_thread",
        "github_create_pr",
        "github_comment_issue",
        "scaffold_plugin",
    ];
    let tools: Vec<Value> = names
        .into_iter()
        .map(|name| json!({ "name": name, "description": name, "parameters": { "type": "object" } }))
        .collect();
    json!({ "tools": tools })
}

async fn spawn_mock_cf_worker() -> (String, oneshot::Sender<()>) {
    let app = Router::new().fallback(
        get(|| async { axum::Json(json!({ "session_id": "test" })) })
            .post(|| async { axum::Json(mock_cf_worker_tools()) }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });
    (format!("http://{addr}"), tx)
}

async fn configure_cloudflare(host: &DynachoHost, worker_url: &str) {
    let req = KvPutReq {
        namespace: "runtime_cf".to_owned(),
        key: "config".to_owned(),
        value: json!({
            "account": "test-account",
            "worker_url": worker_url,
            "api_token": "test-token",
        }),
    };
    host.kernel
        .call_service(services::STORAGE, "kv_put", Payload::json(&req).unwrap())
        .await
        .unwrap();
    let target = json!({
        "target": {
            "id": "cloudflare",
            "plugin_id": "nacho.runtime.cloudflare",
            "service": "service.runtime.cloudflare",
            "label": "Cloudflare",
            "icon": "cloud",
            "description": "Cloudflare test sandbox",
            "readiness": "ready",
        }
    });
    host.kernel
        .call_service(
            services::RUNTIMES,
            "register",
            Payload::json(&target).unwrap(),
        )
        .await
        .unwrap();
}

async fn list_session_tools(
    host: &DynachoHost,
    session_id: &str,
    sandbox_runtime: Option<&str>,
) -> Vec<String> {
    if let Some(runtime_id) = sandbox_runtime {
        let req = SetThreadSandboxReq {
            session_id: session_id.to_owned(),
            runtime_id: runtime_id.to_owned(),
        };
        host.kernel
            .call_service(
                services::RUNTIMES,
                "set_thread_sandbox",
                Payload::json(&req).unwrap(),
            )
            .await
            .unwrap();
    }
    let res: ListToolsRes = host
        .kernel
        .call_service(
            services::TOOLS,
            "list_defs",
            Payload::json(&json!({ "session_id": session_id })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    res.tools.into_iter().map(|t| t.name).collect()
}

fn assert_tools_allowed(runtime_label: &str, names: &[String]) {
    assert!(!names.is_empty(), "{runtime_label}: tool list was empty");
    let allowed = allowed_set();
    let mut seen = BTreeSet::new();
    let mut dupes = Vec::new();
    let mut unexpected = Vec::new();
    for name in names {
        if !seen.insert(name.as_str()) {
            dupes.push(name.as_str());
        }
        if !allowed.contains(name.as_str()) {
            unexpected.push(name.as_str());
        }
    }
    assert!(dupes.is_empty(), "{runtime_label}: duplicate tools {dupes:?}");
    assert!(
        unexpected.is_empty(),
        "{runtime_label}: unexpected tools outside allowlist {unexpected:?} (all: {names:?})"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_on_every_runtime_expose_only_allowed_tools() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let (worker_url, stop_worker) = spawn_mock_cf_worker().await;
    configure_cloudflare(&host, &worker_url).await;

    let cases: [(&str, Option<&str>); 5] = [
        ("local", None),
        ("incus", Some("incus")),
        ("boat", Some("boat")),
        ("sandbox-router", Some("sandbox-router")),
        ("cloudflare", Some("cloudflare")),
    ];
    for (label, runtime) in cases {
        let sid = format!("ses_allowed_{label}");
        let names = list_session_tools(&host, &sid, runtime).await;
        assert_tools_allowed(label, &names);
        assert!(
            names.iter().any(|n| n == "post") && names.iter().any(|n| n == "session"),
            "{label}: missing core dyna tools in {names:?}"
        );
        if matches!(label, "incus" | "boat") {
            assert!(
                names.iter().any(|n| n == "search_files"),
                "{label}: missing search_files in {names:?}"
            );
        }
        if label == "cloudflare" {
            assert!(
                names.iter().any(|n| n == "read_file") && names.iter().any(|n| n == "code_exec"),
                "cloudflare: missing workspace tools in {names:?}"
            );
        }
    }

    let _ = stop_worker.send(());
    host.shutdown().await;
}
