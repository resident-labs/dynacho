use std::sync::{Arc, Mutex};

use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use sha2::{Digest, Sha256};

use super::*;

const FAKE_GITHUB_PLUGIN_ID: &str = "nacho.github";
const BOXED_BEARER: &str = "github-gate-boxed-bearer";

#[derive(Default)]
struct FakeGithubPlugin {
    calls: Mutex<Vec<InvokeToolReq>>,
}

impl FakeGithubPlugin {
    fn calls(&self) -> Vec<InvokeToolReq> {
        self.calls
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }
}

impl PluginInstance for FakeGithubPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: FAKE_GITHUB_PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::GITHUB.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::GITHUB)?;
            for (name, description) in [
                ("github_create_pr", "Open a GitHub Pull Request."),
                ("github_whoami", "Check GitHub authentication."),
            ] {
                let req = RegisterToolReq {
                    plugin_id: FAKE_GITHUB_PLUGIN_ID.to_owned(),
                    service: services::GITHUB.to_owned(),
                    def: ToolDef {
                        name: name.to_owned(),
                        description: description.to_owned(),
                        parameters: json!({ "type": "object" }),
                    },
                };
                let _ = ctx
                    .call_service(services::TOOLS, "register_tool", Payload::json(&req)?)
                    .await?;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method != "invoke_tool" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let req: InvokeToolReq = input.parse_json()?;
            let tool = req.tool_name.clone();
            self.calls
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(req);
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: format!("fake {tool} ok"),
                output: format!("executed {tool}"),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
            })
        })
    }
}

struct GateHarness {
    host: DynachoHost,
    github: Arc<FakeGithubPlugin>,
    boxed_router: axum::Router,
    room_id: String,
    root_id: String,
    child_id: String,
    _data: tempfile::TempDir,
}

async fn boot_gate_harness() -> GateHarness {
    let data = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(data.path().to_owned()),
        no_tunnel: true,
        ..ServeArgs::default()
    };
    let mut file = HostFileConfig::default();
    file.host.git_bind = Some("127.0.0.1:0".to_owned());
    file.plugins.agent_cli.boxed_mcp_base_url = Some("http://127.0.0.1:1".to_owned());
    let config = ResolvedConfig::resolve(&args, file, None).unwrap();
    let host = DynachoHost::boot(&config).await.unwrap();

    let github = Arc::new(FakeGithubPlugin::default());
    host.kernel
        .reload_plugin(FAKE_GITHUB_PLUGIN_ID, Arc::clone(&github), None)
        .await
        .unwrap();
    let (room_id, root_id, child_id) = setup_room_and_child(&host).await;
    let boxed_router = host.boxed_mcp.clone().unwrap();

    GateHarness {
        host,
        github,
        boxed_router,
        room_id,
        root_id,
        child_id,
        _data: data,
    }
}

async fn setup_room_and_child(host: &DynachoHost) -> (String, String, String) {
    let _ = call_service(
        host,
        dyna_profiles::SERVICE,
        "create",
        json!({
            "profile": {
                "name": "codemode-smoke",
                "provider": "openai",
                "model": "mock",
                "codemode_only": true
            }
        }),
    )
    .await;
    let room = call_service(
        host,
        "service.dyna_rooms",
        "create_room",
        json!({ "name": "github-gate", "root_profile": "codemode-smoke" }),
    )
    .await;
    let room_id = room["room"]["id"].as_str().unwrap().to_owned();
    let root_id = room["root_session"]["id"].as_str().unwrap().to_owned();
    let child = call_service(
        host,
        "service.dyna_rooms",
        "owner_start_session",
        json!({
            "room_id": &room_id,
            "name": "worker",
            "parent": &root_id,
            "profile": "codemode-smoke"
        }),
    )
    .await;
    let child_id = child["session"]["id"].as_str().unwrap().to_owned();
    (room_id, root_id, child_id)
}

async fn call_service(host: &DynachoHost, service: &str, method: &str, body: Value) -> Value {
    host.kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn invoke_direct(
    host: &DynachoHost,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let req = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments,
    };
    host.kernel
        .call_service(services::TOOLS, "invoke", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn issue_boxed_run(host: &DynachoHost, session_id: &str, run_id: &str) {
    let digest = format!("{:x}", Sha256::digest(BOXED_BEARER.as_bytes()));
    let _ = call_service(
        host,
        dyna_acp_providers::SERVICE,
        "issue_boxed_run",
        json!({
            "session_id": session_id,
            "run_id": run_id,
            "ttl_ms": 60_000,
            "bearer_sha256": digest,
            "excluded_tools": ["code_exec", "run_command"]
        }),
    )
    .await;
}

async fn call_boxed_mcp(
    router: &axum::Router,
    session_id: &str,
    run_id: &str,
    tool_name: &str,
    arguments: Value,
) -> (StatusCode, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool_name, "arguments": arguments }
    });
    let req = Request::builder()
        .method("POST")
        .uri(format!("/mcp/boxed/{session_id}/{run_id}"))
        .header(header::AUTHORIZATION, format!("Bearer {BOXED_BEARER}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    (status, value)
}

fn pr_args(repo: &str, title: &str) -> Value {
    json!({ "owner": "acme", "repo": repo, "title": title, "head": "feat" })
}

#[tokio::test]
async fn mounted_host_gates_github_writes_on_direct_and_boxed_acp_paths() {
    let harness = boot_gate_harness().await;
    issue_boxed_run(&harness.host, &harness.root_id, "run-root").await;
    issue_boxed_run(&harness.host, &harness.child_id, "run-child").await;

    let direct_child = invoke_direct(
        &harness.host,
        &harness.child_id,
        "github_create_pr",
        pr_args("repo-a", "direct-pr"),
    )
    .await;
    assert!(!direct_child.ok);
    assert_eq!(direct_child.summary, "approval required");
    assert!(direct_child.output.contains("pending approval: op "));
    assert!(harness.github.calls().is_empty());

    let read_only = invoke_direct(&harness.host, &harness.child_id, "github_whoami", json!({})).await;
    assert!(read_only.ok);
    assert_eq!(harness.github.calls().len(), 1);

    let direct_root = invoke_direct(
        &harness.host,
        &harness.root_id,
        "github_create_pr",
        pr_args("repo-a", "root-pr"),
    )
    .await;
    assert!(direct_root.ok);
    assert_eq!(harness.github.calls().len(), 2);

    assert_boxed_gate_and_standing_grant(&harness).await;
    harness.host.shutdown().await;
}

async fn assert_boxed_gate_and_standing_grant(harness: &GateHarness) {
    let (status, excluded) = call_boxed_mcp(
        &harness.boxed_router,
        &harness.child_id,
        "run-child",
        "code_exec",
        json!({ "code": "return 1;", "description": "must stay excluded" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(excluded["error"]["data"]["code"], "tool_excluded");

    let (status, boxed_child) = call_boxed_mcp(
        &harness.boxed_router,
        &harness.child_id,
        "run-child",
        "github_create_pr",
        pr_args("repo-a", "boxed-pr"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let child_res: InvokeToolRes = serde_json::from_value(boxed_child["result"].clone()).unwrap();
    assert!(!child_res.ok);
    assert_eq!(child_res.summary, "approval required");
    assert!(child_res.output.contains("pending approval: op "));
    assert_eq!(harness.github.calls().len(), 2);

    let (status, boxed_root) = call_boxed_mcp(
        &harness.boxed_router,
        &harness.root_id,
        "run-root",
        "github_create_pr",
        pr_args("repo-a", "root-boxed-pr"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let root_res: InvokeToolRes = serde_json::from_value(boxed_root["result"].clone()).unwrap();
    assert!(root_res.ok);
    assert_eq!(harness.github.calls().len(), 3);

    assert_standing_grant_allows_repo_a(harness).await;
    assert_other_repo_remains_gated_until_approved(harness).await;
}

async fn assert_standing_grant_allows_repo_a(harness: &GateHarness) {
    let _ = call_service(
        &harness.host,
        dyna_ops::SERVICE,
        "link_op",
        json!({
            "session_id": &harness.root_id,
            "room_id": &harness.room_id,
            "payload": {
                "action": "grant",
                "session": &harness.child_id,
                "kinds": ["github.github_create_pr.acme/repo-a"]
            }
        }),
    )
    .await;

    let granted_direct = invoke_direct(
        &harness.host,
        &harness.child_id,
        "github_create_pr",
        pr_args("repo-a", "granted-direct"),
    )
    .await;
    assert!(granted_direct.ok);
    assert_eq!(harness.github.calls().len(), 4);

    let (status, granted_boxed) = call_boxed_mcp(
        &harness.boxed_router,
        &harness.child_id,
        "run-child",
        "github_create_pr",
        pr_args("repo-a", "granted-boxed"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let granted_res: InvokeToolRes =
        serde_json::from_value(granted_boxed["result"].clone()).unwrap();
    assert!(granted_res.ok);
    assert_eq!(harness.github.calls().len(), 5);
}

async fn assert_other_repo_remains_gated_until_approved(harness: &GateHarness) {
    let (status, boxed_other) = call_boxed_mcp(
        &harness.boxed_router,
        &harness.child_id,
        "run-child",
        "github_create_pr",
        pr_args("repo-b", "other-repo-pr"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let other_res: InvokeToolRes = serde_json::from_value(boxed_other["result"].clone()).unwrap();
    assert!(!other_res.ok);
    assert!(other_res.output.contains("pending approval: op "));
    assert_eq!(harness.github.calls().len(), 5);

    let listed = call_service(
        &harness.host,
        dyna_ops::SERVICE,
        "op_list",
        json!({ "room_id": &harness.room_id }),
    )
    .await;
    let op_id = listed["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["kind"] == "github.github_create_pr.acme/repo-b")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let decided = call_service(
        &harness.host,
        dyna_ops::SERVICE,
        "op_decide",
        json!({
            "id": op_id,
            "decision": "allow",
            "actor_session": &harness.root_id
        }),
    )
    .await;
    assert_eq!(decided["operation"]["state"], "done");
    let calls = harness.github.calls();
    assert_eq!(calls.len(), 6);
    assert_eq!(calls[5].session_id, harness.child_id);
    assert_eq!(calls[5].tool_name, "github_create_pr");
    assert_eq!(calls[5].arguments["repo"], "repo-b");
}
