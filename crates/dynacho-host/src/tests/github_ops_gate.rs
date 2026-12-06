use std::sync::{Arc, Mutex};

use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{
    GetSessionToolModeReq, InvokeToolReq, InvokeToolRes, RegisterToolReq, SessionToolModeRes,
    SetSessionToolModeReq, ToolMode,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};

use super::*;

const FAKE_GITHUB_PLUGIN_ID: &str = "nacho.github";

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
                ("github_get_file", "Read a file from GitHub."),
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
    room_a_id: String,
    root_a_id: String,
    child_a_id: String,
}

async fn boot_gate_harness() -> GateHarness {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let github = Arc::new(FakeGithubPlugin::default());
    host.kernel
        .reload_plugin(FAKE_GITHUB_PLUGIN_ID, github.clone(), None)
        .await
        .unwrap();

    let _ = call_service(
        &host,
        dyna_profiles::SERVICE,
        "create",
        json!({
            "profile": {
                "name": "normal-smoke",
                "provider": "openai",
                "model": "mock"
            }
        }),
    )
    .await;
    let room_a = call_service(
        &host,
        "service.dyna_rooms",
        "create_room",
        json!({ "name": "room-a", "root_profile": "normal-smoke" }),
    )
    .await;
    let room_a_id = room_a["room"]["id"].as_str().unwrap().to_owned();
    let root_a_id = room_a["root_session"]["id"].as_str().unwrap().to_owned();
    let child_a = call_service(
        &host,
        "service.dyna_rooms",
        "owner_start_session",
        json!({
            "room_id": &room_a_id,
            "name": "worker-a",
            "parent": &root_a_id,
            "profile": "normal-smoke"
        }),
    )
    .await;
    let child_a_id = child_a["session"]["id"].as_str().unwrap().to_owned();
    register_test_repos(&host, &room_a_id).await;

    GateHarness {
        host,
        github,
        room_a_id,
        root_a_id,
        child_a_id,
    }
}

async fn register_test_repos(host: &DynachoHost, room_a_id: &str) {
    for repo in ["acme/repo-a", "acme/repo-temp"] {
        let _ = call_service(
            host,
            "service.dyna_rooms",
            "register_repo",
            json!({ "room_id": room_a_id, "repo": repo }),
        )
        .await;
    }
    let room_b = call_service(
        host,
        "service.dyna_rooms",
        "create_room",
        json!({ "name": "room-b", "root_profile": "normal-smoke" }),
    )
    .await;
    let room_b_id = room_b["room"]["id"].as_str().unwrap();
    let _ = call_service(
        host,
        "service.dyna_rooms",
        "register_repo",
        json!({ "room_id": room_b_id, "repo": "acme/repo-b" }),
    )
    .await;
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

fn pr_args(repo: &str, title: &str) -> Value {
    json!({ "owner": "acme", "repo": repo, "title": title, "head": "feat" })
}

#[tokio::test]
async fn mounted_host_gates_github_reads_and_writes_by_room_and_authority() {
    let harness = boot_gate_harness().await;

    let in_room_read = invoke_direct(
        &harness.host,
        &harness.child_a_id,
        "github_get_file",
        json!({ "owner": "acme", "repo": "repo-a", "path": "README.md" }),
    )
    .await;
    assert!(in_room_read.ok);
    assert_eq!(harness.github.calls().len(), 1);

    for caller in [&harness.root_a_id, &harness.child_a_id] {
        let out_read = invoke_direct(
            &harness.host,
            caller,
            "github_get_file",
            json!({ "owner": "acme", "repo": "repo-b", "path": "secret.txt" }),
        )
        .await;
        assert!(!out_read.ok);
        let body: Value = serde_json::from_str(&out_read.output).unwrap();
        assert_eq!(body["state"], "denied");
    }
    assert_eq!(harness.github.calls().len(), 1);

    let child_pending = invoke_direct(
        &harness.host,
        &harness.child_a_id,
        "github_create_pr",
        pr_args("repo-a", "child-pr"),
    )
    .await;
    assert!(!child_pending.ok);
    let receipt: Value = serde_json::from_str(&child_pending.output).unwrap();
    assert_eq!(receipt["state"], "pending");
    assert!(receipt["id"].as_str().unwrap().starts_with("op_"));
    assert_eq!(harness.github.calls().len(), 1);

    assert_root_grant_and_removed_repo(&harness).await;
    harness.host.shutdown().await;
}

async fn assert_root_grant_and_removed_repo(harness: &GateHarness) {
    let root_write = invoke_direct(
        &harness.host,
        &harness.root_a_id,
        "github_create_pr",
        pr_args("repo-a", "root-pr"),
    )
    .await;
    assert!(root_write.ok);
    assert_eq!(harness.github.calls().len(), 2);

    let _ = call_service(
        &harness.host,
        dyna_ops::SERVICE,
        "link_op",
        json!({
            "session_id": &harness.root_a_id,
            "room_id": &harness.room_a_id,
            "payload": {
                "action": "grant",
                "session": &harness.child_a_id,
                "kinds": ["github.github_create_pr.acme/repo-a"]
            }
        }),
    )
    .await;
    let granted = invoke_direct(
        &harness.host,
        &harness.child_a_id,
        "github_create_pr",
        pr_args("repo-a", "granted-pr"),
    )
    .await;
    assert!(granted.ok);
    assert_eq!(harness.github.calls().len(), 3);
    assert_removed_repo_denies_deferred_approval(harness).await;
}

async fn assert_removed_repo_denies_deferred_approval(harness: &GateHarness) {
    let pending_temp = invoke_direct(
        &harness.host,
        &harness.child_a_id,
        "github_create_pr",
        pr_args("repo-temp", "temp-pr"),
    )
    .await;
    let temp_receipt: Value = serde_json::from_str(&pending_temp.output).unwrap();
    let temp_op_id = temp_receipt["id"].as_str().unwrap();

    let _ = call_service(
        &harness.host,
        "service.dyna_rooms",
        "unregister_repo",
        json!({ "room_id": &harness.room_a_id, "repo": "acme/repo-temp" }),
    )
    .await;
    let decided = call_service(
        &harness.host,
        dyna_ops::SERVICE,
        "op_decide",
        json!({
            "id": temp_op_id,
            "decision": "allow",
            "actor_session": &harness.root_a_id
        }),
    )
    .await;
    assert_eq!(decided["operation"]["state"], "failed");
    assert_eq!(decided["operation"]["result"]["cause"], "repo_not_in_room");
    assert_eq!(harness.github.calls().len(), 3);
}

#[tokio::test]
async fn mounted_host_refuses_direct_github_write_in_codemode_only_mode() {
    let harness = boot_gate_harness().await;
    let set_req = SetSessionToolModeReq {
        session_id: harness.root_a_id.clone(),
        mode: ToolMode::CodemodeOnly,
    };
    let _ = harness
        .host
        .kernel
        .call_service(
            services::TOOLS,
            "set_session_tool_mode",
            Payload::json(&set_req).unwrap(),
        )
        .await
        .unwrap();
    let get_req = GetSessionToolModeReq {
        session_id: harness.root_a_id.clone(),
    };
    let mode_res: SessionToolModeRes = harness
        .host
        .kernel
        .call_service(
            services::TOOLS,
            "get_session_tool_mode",
            Payload::json(&get_req).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(mode_res.mode, ToolMode::CodemodeOnly);

    let refused = invoke_direct(
        &harness.host,
        &harness.root_a_id,
        "github_create_pr",
        pr_args("repo-a", "blocked-direct"),
    )
    .await;
    assert!(!refused.ok);
    assert!(refused.output.contains("disabled"));
    assert!(harness.github.calls().is_empty());
    harness.host.shutdown().await;
}

#[tokio::test]
async fn host_guard_fails_closed_across_safe_mode_and_plugin_reloads() {
    let safe_host = DynachoHost::boot_in_memory(&PluginsConfig::default(), true)
        .await
        .unwrap();
    let safe_github = Arc::new(FakeGithubPlugin::default());
    safe_host
        .kernel
        .reload_plugin(FAKE_GITHUB_PLUGIN_ID, safe_github.clone(), None)
        .await
        .unwrap();
    safe_host.kernel.unload(dyna_ops::ID).await.unwrap();
    let safe_res = invoke_direct(
        &safe_host,
        "safe-session",
        "github_create_pr",
        pr_args("repo-a", "safe-blocked"),
    )
    .await;
    assert!(!safe_res.ok);
    let safe_body: Value = serde_json::from_str(&safe_res.output).unwrap();
    assert_eq!(safe_body["error"], "github_gate_unavailable");
    assert_eq!(safe_body["state"], "denied");
    assert!(safe_github.calls().is_empty());
    safe_host.shutdown().await;

    assert_reload_orders_preserve_fail_closed_gate().await;
}

async fn assert_reload_orders_preserve_fail_closed_gate() {
    let harness = boot_gate_harness().await;
    harness.host.kernel.unload(dyna_ops::ID).await.unwrap();

    let reloaded_github = Arc::new(FakeGithubPlugin::default());
    harness
        .host
        .kernel
        .reload_plugin(FAKE_GITHUB_PLUGIN_ID, reloaded_github.clone(), None)
        .await
        .unwrap();
    let blocked = invoke_direct(
        &harness.host,
        &harness.root_a_id,
        "github_create_pr",
        pr_args("repo-a", "while-ops-unloaded"),
    )
    .await;
    assert!(!blocked.ok);
    let blocked_body: Value = serde_json::from_str(&blocked.output).unwrap();
    assert_eq!(blocked_body["error"], "github_gate_unavailable");
    assert!(reloaded_github.calls().is_empty());

    harness
        .host
        .kernel
        .register_plugin(
            Arc::new(dyna_ops::DynaOpsNativePlugin::new()),
            Payload::empty(),
        )
        .await
        .unwrap();
    let restored_root = invoke_direct(
        &harness.host,
        &harness.root_a_id,
        "github_create_pr",
        pr_args("repo-a", "after-ops-restore"),
    )
    .await;
    assert!(restored_root.ok);
    assert_eq!(reloaded_github.calls().len(), 1);

    let restored_child = invoke_direct(
        &harness.host,
        &harness.child_a_id,
        "github_create_pr",
        pr_args("repo-a", "child-after-restore"),
    )
    .await;
    assert!(!restored_child.ok);
    let child_body: Value = serde_json::from_str(&restored_child.output).unwrap();
    assert_eq!(child_body["state"], "pending");
    assert_eq!(reloaded_github.calls().len(), 1);
    harness.host.shutdown().await;
}
