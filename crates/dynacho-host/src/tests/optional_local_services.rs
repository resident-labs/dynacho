use std::path::Path;
use std::sync::Arc;

use nacho_contracts::runtime::{
    METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS, SandboxEnsureReq,
    SandboxEnsureRes,
};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{
    BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance, PluginState,
};
use serde_json::{Value, json};

const FAKE_SANDBOX_ID: &str = "test.optional-local-sandbox";
const FAKE_SANDBOX_SERVICE: &str = "service.test_optional_local_sandbox";
const FAKE_SANDBOX_RUNTIME: &str = "optional-local-fake-sandbox";

struct FakeSandbox;

impl PluginInstance for FakeSandbox {
    fn describe(&self) -> Manifest {
        Manifest {
            id: FAKE_SANDBOX_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![FAKE_SANDBOX_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(FAKE_SANDBOX_SERVICE)?;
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
            match method {
                METHOD_SANDBOX_LIST_TOOLS => Payload::json(&json!({ "tools": [] })),
                METHOD_SANDBOX_ENSURE => {
                    let req: SandboxEnsureReq = input.parse_json()?;
                    Payload::json(&SandboxEnsureRes {
                        session_id: req.session_id,
                        runtime_id: FAKE_SANDBOX_RUNTIME.to_owned(),
                        ready: true,
                        instance_id: Some("fake-box-1".to_owned()),
                        detail: None,
                    })
                }
                METHOD_SANDBOX_INVOKE_TOOL => {
                    let req: InvokeToolReq = input.parse_json()?;
                    let cmd = req.arguments["command"].as_str().unwrap_or_default();
                    let dir = cmd
                        .strip_prefix("d='")
                        .and_then(|rest| rest.split('\'').next())
                        .unwrap_or("/tmp/dyna-jobs/j0");
                    let id = dir.rsplit_once('/').map_or(dir, |(_, id)| id);
                    let marker = format!("@dyna-job-result:{id}@");
                    let output = format!("{marker}0 1700000000 b2sK{marker}\n");
                    Payload::json(&InvokeToolRes {
                        ok: true,
                        summary: "fake sandbox".to_owned(),
                        output,
                        file_path: None,
                        additions: 0,
                        deletions: 0,
                        backend_used: Some("fake".to_owned()),
                        exit_code: Some(0),
                    })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

async fn boot_kernel_with_jobs(
    agents_md_path: &Path,
    unload_local_workspace: bool,
) -> nacho_kernel::Kernel {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, true)
        .await
        .unwrap();
    if unload_local_workspace {
        kernel.unload("nacho.host.workspace-local").await.unwrap();
    }
    for (plugin, config) in [
        (
            Arc::new(dyna_rooms::DynaRoomsNativePlugin::new()) as Arc<dyn PluginInstance>,
            Payload::empty(),
        ),
        (
            Arc::new(dyna_jobs::DynaJobsNativePlugin::new()) as Arc<dyn PluginInstance>,
            Payload::empty(),
        ),
        (
            Arc::new(dyna_agents_md::DynaAgentsMdNativePlugin::new()) as Arc<dyn PluginInstance>,
            Payload::json(&json!({ "extra_paths": [agents_md_path.to_string_lossy()] })).unwrap(),
        ),
    ] {
        kernel.register_plugin(plugin, config).await.unwrap();
    }
    kernel
}

async fn call_jobs_tool(
    kernel: &nacho_kernel::Kernel,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    kernel
        .call_service(
            dyna_jobs::manifest::SERVICE,
            "invoke_tool",
            Payload::json(&json!({
                "session_id": session_id,
                "tool_name": tool_name,
                "arguments": arguments,
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn register_and_bind_fake_sandbox(kernel: &nacho_kernel::Kernel, session_id: &str) {
    kernel
        .register_plugin(Arc::new(FakeSandbox), Payload::empty())
        .await
        .unwrap();
    kernel
        .call_service(
            services::RUNTIMES,
            "register",
            Payload::json(&json!({
                "target": {
                    "id": FAKE_SANDBOX_RUNTIME,
                    "plugin_id": FAKE_SANDBOX_ID,
                    "service": FAKE_SANDBOX_SERVICE,
                    "label": "Fake sandbox",
                    "icon": "",
                    "description": "Mounted fake sandbox",
                    "readiness": "ready"
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    kernel
        .call_service(
            services::RUNTIMES,
            "set_thread_sandbox",
            Payload::json(&json!({
                "session_id": session_id,
                "runtime_id": FAKE_SANDBOX_RUNTIME,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

async fn assert_agents_md_hidden(kernel: &nacho_kernel::Kernel, session_id: &str) {
    let prompt: Value = kernel
        .emit(
            "agent.system_prompt",
            Payload::json(&json!({ "session_id": session_id, "base": "", "sections": [] }))
                .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let sections = prompt["sections"].as_array().unwrap();
    assert!(!sections.iter().any(|s| s["id"] == dyna_agents_md::ID));
}

#[tokio::test]
async fn jobs_and_agents_md_mount_and_run_without_local_shell_or_fs() {
    let dir = tempfile::tempdir().unwrap();
    let agents_md = dir.path().join("AGENTS.md");
    std::fs::write(&agents_md, "Local project rules.").unwrap();
    let kernel = boot_kernel_with_jobs(&agents_md, true).await;
    let plugins = kernel.status().plugins;
    for id in [dyna_jobs::manifest::ID, dyna_agents_md::ID] {
        assert!(
            plugins
                .iter()
                .any(|p| p.id == id && p.state == PluginState::Active),
            "{id} must be Active without local shell/fs: {plugins:?}"
        );
    }
    for (tool_name, args) in [
        (
            "run_command",
            json!({ "command": "echo hi", "description": "unbound shell" }),
        ),
        (
            "code_exec",
            json!({ "code": "return 1;", "description": "unbound js", "language": "js" }),
        ),
    ] {
        let job_res = call_jobs_tool(&kernel, "s_no_local", tool_name, args).await;
        assert_eq!(job_res["ok"], false, "{tool_name}: {job_res}");
        assert_eq!(
            job_res["summary"], "error [sandbox_required]",
            "{tool_name}: {job_res}"
        );
        assert!(job_res["backend_used"].is_null(), "{tool_name}: {job_res}");
    }
    let status = call_jobs_tool(&kernel, "s_no_local", "job", json!({ "action": "status" })).await;
    assert_eq!(status["ok"], true);
    let status_out = status["output"].as_str().unwrap_or_default();
    assert!(
        status_out.contains("failed"),
        "expected terminal failed job: {status_out}"
    );
    assert!(
        !status_out.contains("stopping"),
        "job must not stay stopping: {status_out}"
    );

    assert_agents_md_hidden(&kernel, "s_no_local").await;
}

#[tokio::test]
async fn bound_sandbox_job_succeeds_without_local_shell_or_fs() {
    let dir = tempfile::tempdir().unwrap();
    let agents_md = dir.path().join("AGENTS.md");
    std::fs::write(&agents_md, "Local project rules.").unwrap();
    let kernel = boot_kernel_with_jobs(&agents_md, true).await;

    assert_jobs_tools_replace_builtins(&kernel).await;
    register_and_bind_fake_sandbox(&kernel, "s_bound").await;
    let ok_res = call_jobs_tool(
        &kernel,
        "s_bound",
        "run_command",
        json!({ "command": "echo ok", "description": "bound sandbox run" }),
    )
    .await;
    assert_eq!(ok_res["ok"], true, "{ok_res}");
    assert_eq!(ok_res["exit_code"], 0, "{ok_res}");
    assert_eq!(ok_res["output"], "ok\n", "{ok_res}");
    assert_eq!(ok_res["backend_used"], "sandbox", "{ok_res}");
}

async fn invoke_standard_tool(
    kernel: &nacho_kernel::Kernel,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: session_id.to_owned(),
                tool_name: tool_name.to_owned(),
                arguments,
                host_only: false,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn assert_jobs_tools_replace_builtins(kernel: &nacho_kernel::Kernel) {
    let defs: Value = kernel
        .call_service(services::TOOLS, "list_defs", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let tools = defs["tools"].as_array().unwrap();
    let run_defs: Vec<&Value> = tools
        .iter()
        .filter(|tool| tool["name"].as_str() == Some("run_command"))
        .collect();
    assert_eq!(
        run_defs.len(),
        1,
        "expected single Jobs run_command: {run_defs:?}"
    );
    assert!(
        run_defs[0]["description"]
            .as_str()
            .unwrap_or_default()
            .contains("job tool"),
        "builtin run_command must stay disabled: {run_defs:?}"
    );
    let code_defs: Vec<&Value> = tools
        .iter()
        .filter(|tool| tool["name"].as_str() == Some("code_exec"))
        .collect();
    assert_eq!(
        code_defs.len(),
        1,
        "expected single Jobs code_exec: {code_defs:?}"
    );
    assert_eq!(
        code_defs[0]["parameters"]["required"],
        json!(["code", "description", "language"]),
        "builtin code_exec must stay disabled: {code_defs:?}"
    );
}

#[tokio::test]
async fn unbound_and_local_jobs_fail_closed_even_when_local_shell_and_codemode_are_mounted() {
    let dir = tempfile::tempdir().unwrap();
    let agents_md = dir.path().join("AGENTS.md");
    std::fs::write(&agents_md, "Local project rules.").unwrap();
    let kernel = boot_kernel_with_jobs(&agents_md, false).await;
    let sentinel = dir.path().join("must-not-exist");

    assert_jobs_tools_replace_builtins(&kernel).await;
    kernel
        .call_service(
            services::RUNTIMES,
            "set_thread_sandbox",
            Payload::json(&json!({
                "session_id": "s_explicit_local",
                "runtime_id": "local",
            }))
            .unwrap(),
        )
        .await
        .unwrap();

    for session_id in ["s_unbound", "s_explicit_local"] {
        let shell_res = invoke_standard_tool(
            &kernel,
            session_id,
            "run_command",
            json!({
                "command": format!("touch '{}'", sentinel.display()),
                "description": "must not touch host"
            }),
        )
        .await;
        assert_eq!(shell_res["ok"], false, "{session_id}: {shell_res}");
        assert_eq!(shell_res["summary"], "error [sandbox_required]");
        assert!(shell_res["backend_used"].is_null());

        let code_res = invoke_standard_tool(
            &kernel,
            session_id,
            "code_exec",
            json!({
                "code": "return 1;",
                "description": "must not run host codemode",
                "language": "js"
            }),
        )
        .await;
        assert_eq!(code_res["ok"], false, "{session_id}: {code_res}");
        assert_eq!(code_res["summary"], "error [sandbox_required]");
        assert!(code_res["backend_used"].is_null());
    }
    assert!(!sentinel.exists(), "local shell must never execute on host");
}
