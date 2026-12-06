use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::KvPutReq;
use nacho_contracts::tools::ListToolsRes;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use sandbox_binding::SetThreadSandboxReq;
use serde_json::{Value, json};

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
    "history",
    "github_whoami",
    "github_create_repo",
    "github_create_branch",
    "github_get_file",
    "github_put_file",
    "github_commit_files",
    "github_create_pr",
    "github_list_prs",
    "github_read_pr",
    "github_merge_pr",
    "github_create_issue",
    "github_list_issues",
    "github_comment_issue",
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
        .map(
            |name| json!({ "name": name, "description": name, "parameters": { "type": "object" } }),
        )
        .collect();
    json!({ "tools": tools })
}

const HTTP_PLUGIN_ID: &str = "nacho.host.http-local";
const WORKER_URL: &str = "https://worker.example.test";

#[derive(Default)]
struct MockCloudflareHttp {
    requests: Mutex<Vec<String>>,
}

impl PluginInstance for MockCloudflareHttp {
    fn describe(&self) -> Manifest {
        Manifest {
            id: HTTP_PLUGIN_ID.to_owned(),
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
            assert_eq!(request.method, "POST");
            assert!(request.url.ends_with("/service/service.tools/list_defs"));
            self.requests.lock().unwrap().push(request.url);
            Payload::json(&HttpResponse {
                status: 200,
                headers: Default::default(),
                body: mock_cf_worker_tools().to_string(),
            })
        })
    }
}

async fn configure_cloudflare(host: &DynachoHost) {
    let req = KvPutReq {
        namespace: "runtime_cf".to_owned(),
        key: "config".to_owned(),
        value: json!({
            "account": "test-account",
            "worker_url": WORKER_URL,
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
    host.kernel
        .call_service(
            "service.sandbox_router",
            "configure",
            Payload::json(&json!({ "isolate_runtime_id": "cloudflare" })).unwrap(),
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
    assert!(
        dupes.is_empty(),
        "{runtime_label}: duplicate tools {dupes:?}"
    );
    assert!(
        unexpected.is_empty(),
        "{runtime_label}: unexpected tools outside allowlist {unexpected:?} (all: {names:?})"
    );
}

#[tokio::test]
async fn room_session_exposes_exactly_the_dyna_tool_set() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));
    create_smoke_profile(&router).await;
    let (status, room) = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_rooms",
        "create_room",
        json!({"name": "tool-inventory", "root_profile": "smoke"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{room}");
    let session_id = room["root_session"]["id"].as_str().unwrap();
    let names = list_session_tools(&host, session_id, None).await;
    assert!(
        host.kernel
            .status()
            .active_services
            .iter()
            .any(|service| service == services::GITHUB),
        "upstream nacho.github service should be active"
    );
    assert_tools_allowed("local room session", &names);
    assert_eq!(
        names.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        allowed_set()
    );
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_on_every_runtime_expose_only_allowed_tools() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let http = Arc::new(MockCloudflareHttp::default());
    host.kernel
        .reload_plugin(HTTP_PLUGIN_ID, http.clone(), None)
        .await
        .unwrap();
    configure_cloudflare(&host).await;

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
        for tool in ["post", "session", "history"] {
            assert!(
                names.iter().any(|name| name == tool),
                "{label}: missing {tool} in {names:?}"
            );
        }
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

    let requested = http.requests.lock().unwrap().clone();
    assert_eq!(
        requested,
        [
            format!(
                "{WORKER_URL}/sessions/ses_allowed_sandbox-router/service/service.tools/list_defs"
            ),
            format!("{WORKER_URL}/sessions/ses_allowed_cloudflare/service/service.tools/list_defs"),
        ]
    );
    host.shutdown().await;
}
