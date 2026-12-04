use std::path::Path;
use std::sync::Arc;

use nacho_kernel::{Payload, PluginInstance, PluginState};
use serde_json::{Value, json};

async fn boot_kernel_without_local_workspace(agents_md_path: &Path) -> nacho_kernel::Kernel {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, true)
        .await
        .unwrap();
    kernel.unload("nacho.host.workspace-local").await.unwrap();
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

#[tokio::test]
async fn jobs_and_agents_md_mount_and_run_without_local_shell_or_fs() {
    let dir = tempfile::tempdir().unwrap();
    let agents_md = dir.path().join("AGENTS.md");
    std::fs::write(&agents_md, "Local project rules.").unwrap();
    let kernel = boot_kernel_without_local_workspace(&agents_md).await;
    let plugins = kernel.status().plugins;
    for id in [dyna_jobs::manifest::ID, dyna_agents_md::ID] {
        assert!(
            plugins.iter().any(|p| p.id == id && p.state == PluginState::Active),
            "{id} must be Active without local shell/fs: {plugins:?}"
        );
    }
    kernel
        .call_service(
            nacho_contracts::services::PROJECTS,
            "set_session_root",
            Payload::json(&json!({
                "session_id": "s_no_local",
                "root_path": dir.path().to_string_lossy(),
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let job_res: Value = kernel
        .call_service(
            dyna_jobs::manifest::SERVICE,
            "invoke_tool",
            Payload::json(&json!({
                "session_id": "s_no_local",
                "tool_name": "run_command",
                "arguments": { "command": "echo hi", "description": "local without shell" }
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(job_res["ok"], false);
    assert!(
        job_res["output"]
            .as_str()
            .unwrap_or_default()
            .contains("service.shell_local is not mounted"),
        "unexpected jobs output: {job_res}"
    );
    let prompt: Value = kernel
        .emit(
            "agent.system_prompt",
            Payload::json(&json!({ "session_id": "s_no_local", "base": "", "sections": [] }))
                .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let sections = prompt["sections"].as_array().unwrap();
    assert!(!sections.iter().any(|s| s["id"] == dyna_agents_md::ID));
}
