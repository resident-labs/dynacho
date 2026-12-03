use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::agy::AgyVendor;
use crate::agy::config::APP_DATA_DIR;
use crate::api;
use crate::claude::ClaudeVendor;
use crate::claude::stream::can_use_tool_decision;
use crate::vendor::VendorTransport;
use crate::vibe::VibeVendor;

fn permission_prompt(name: &str) -> Value {
    json!({
        "toolCall": { "name": name, "rawInput": {} },
        "options": [
            { "kind": "allow_once", "optionId": "allow_once" },
            { "kind": "reject_once", "optionId": "reject_once" }
        ]
    })
}

fn capture_acp_factory(
    log: Arc<FakeAcpLog>,
    specs: Arc<Mutex<Vec<VendorLaunchSpec>>>,
) -> ClientFactory {
    Arc::new(move |transport, spec, _cwd| {
        assert_eq!(transport, VendorTransport::Acp);
        specs.lock().unwrap().push(spec.clone());
        let (client_read, server_write) = tokio::io::duplex(65_536);
        let (server_read, client_write) = tokio::io::duplex(65_536);
        let log = Arc::clone(&log);
        tokio::spawn(run_fake_acp(server_read, server_write, log));
        Ok(SessionClient::Acp(AcpClient::from_io(
            client_read,
            client_write,
        )))
    })
}

fn turn_req(sid: &str, provider: &str, model: &str) -> Value {
    json!({
        "session_id": sid,
        "prompt": "ping",
        "images": [],
        "model_config": { "provider": provider, "model": model },
        "max_steps": 4,
    })
}

#[tokio::test]
async fn agy_launch_writes_lockdown_config_and_rejects_builtin_permissions() {
    let log = Arc::new(FakeAcpLog::default());
    let specs = Arc::new(Mutex::new(Vec::new()));
    log.ask_permissions.lock().unwrap().extend([
        permission_prompt("run_command"),
        permission_prompt("read_file"),
        permission_prompt("swarm"),
        permission_prompt("invoke_subagent"),
        permission_prompt("manage_task"),
        permission_prompt("list_resources"),
        permission_prompt("read_resource"),
        permission_prompt("mcp_sandbox_read_file"),
    ]);
    let dir = temp_data_dir("lockdown-agy");
    let vendor: Arc<dyn AcpVendor> =
        Arc::new(AgyVendor::new(dir.join("agy"), "/usr/local/bin/dyna-agy-hook"));
    let mut state = AgentCliState::new(dir.clone(), vec![vendor]);
    state.retry_delays = [Duration::from_millis(1), Duration::from_millis(1)];
    state.client_factory = Some(capture_acp_factory(Arc::clone(&log), Arc::clone(&specs)));
    let host = FakeHost::new();

    api::dispatch(&state, &host, "run_turn", turn_req("s_agy", "antigravity", "gemini-3-pro"))
        .await
        .unwrap();

    let spec = specs.lock().unwrap().pop().unwrap();
    assert!(spec.clear_env);
    assert!(spec.args.windows(2).any(|w| w == ["--agent", "dyna"]));
    assert!(spec.args.iter().any(|a| a == "--include-default-customizations=false"));
    assert!(spec.args.iter().any(|a| a == "--disable-telemetry"));
    assert!(spec.env.iter().any(|(k, v)| k == "AGY_CLI_DISABLE_AUTO_UPDATE" && v == "true"));

    let acct = dir.join("antigravity/accounts/default");
    let agent_md = fs::read_to_string(acct.join("config/agents/dyna.md")).unwrap();
    for line in [
        "name: dyna",
        "excludeDefaultComponents: true",
        "inheritCustomizations: false",
        "inheritMcp: true",
        "tools: []",
        "skills: []",
        "plugins: []",
    ] {
        assert!(agent_md.contains(line), "missing {line}");
    }
    let hooks: Value =
        serde_json::from_slice(&fs::read(acct.join("config/hooks.json")).unwrap()).unwrap();
    assert_eq!(hooks["dyna-deny-builtins"]["PreToolUse"][0]["matcher"], "*");
    let settings: Value =
        serde_json::from_slice(&fs::read(acct.join(APP_DATA_DIR).join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["disableSlashCommands"], true);
    assert_eq!(settings["allowNonWorkspaceAccess"], false);

    let replies = log.permission_replies.lock().unwrap();
    assert_eq!(replies.len(), 8);
    for reply in &replies[..7] {
        assert_eq!(reply["result"]["outcome"]["optionId"], "reject_once");
    }
    assert_eq!(replies[7]["result"]["outcome"]["optionId"], "allow_once");
}

#[tokio::test]
async fn vibe_launch_writes_lockdown_config_and_rejects_builtin_permissions() {
    let log = Arc::new(FakeAcpLog::default());
    let specs = Arc::new(Mutex::new(Vec::new()));
    log.ask_permissions.lock().unwrap().extend([
        permission_prompt("bash"),
        permission_prompt("read_file"),
        permission_prompt("todo"),
        permission_prompt("mcp_sandbox_read_file"),
    ]);
    let dir = temp_data_dir("lockdown-vibe");
    let vendor: Arc<dyn AcpVendor> = Arc::new(VibeVendor::new(dir.join("vibe-acp")));
    let mut state = AgentCliState::new(dir.clone(), vec![vendor]);
    state.retry_delays = [Duration::from_millis(1), Duration::from_millis(1)];
    state.client_factory = Some(capture_acp_factory(Arc::clone(&log), Arc::clone(&specs)));
    let host = FakeHost::new();

    api::dispatch(&state, &host, "run_turn", turn_req("s_vibe", "mistral-vibe", "mistral-large-4-0"))
        .await
        .unwrap();

    let spec = specs.lock().unwrap().pop().unwrap();
    assert!(spec.clear_env);
    let acct = dir.join("mistral-vibe/accounts/default");
    let cfg = fs::read_to_string(acct.join("config.toml")).unwrap();
    for required in [
        "enable_telemetry = false",
        "enable_update_checks = false",
        "enable_auto_update = false",
        "enable_notifications = false",
        "enable_connectors = false",
        "experimental_enable_document_library_connector = false",
        "experimental_enable_mistral_mcp_connector = false",
        "enable_subagents = false",
        "enable_background_processes = false",
        "include_project_context = false",
        "auto_worktree = false",
        "outside_workdir = \"deny\"",
        "enabled_agents = [\"dyna\", \"dyna-*\"]",
        "disabled_skills = [\"*\"]",
        "experimental_enable_registry_skills = false",
        "disabled_plugins = [\"*\"]",
        "experimental_enable_remote_plugins = false",
    ] {
        assert!(cfg.contains(required), "missing {required}");
    }

    let replies = log.permission_replies.lock().unwrap();
    assert_eq!(replies.len(), 4);
    for reply in &replies[..3] {
        assert_eq!(reply["result"]["outcome"]["optionId"], "reject_once");
    }
    assert_eq!(replies[3]["result"]["outcome"]["optionId"], "allow_once");
}

#[test]
fn claude_launch_locks_down_tools_slash_commands_auto_memory_and_permissions() {
    let dir = temp_data_dir("lockdown-claude");
    let acct = dir.join("claude-code/accounts/default");
    let cwd = dir.join("sessions/s_claude/cwd");
    fs::create_dir_all(&cwd).unwrap();

    let vendor = ClaudeVendor::new(PathBuf::from("/usr/local/bin/claude"));
    let mcp = vec![json!({
        "name": "sandbox",
        "type": "http",
        "url": "http://127.0.0.1:4444/mcp/s_claude/sandbox",
        "headers": [{ "name": "Authorization", "value": "Bearer tok" }]
    })];
    let spec = vendor
        .prepare_launch(&LaunchContext {
            account_dir: &acct,
            session_cwd: &cwd,
            session_id: "s_claude",
            model: "claude-sonnet-4-6",
            system_prompt: "Dyna prompt",
            mcp_servers: &mcp,
            resume_session_id: None,
        })
        .unwrap();

    assert!(spec.args.windows(2).any(|w| w == ["--tools", ""]));
    assert!(spec.args.windows(2).any(|w| w == ["--setting-sources", ""]));
    assert!(spec.args.iter().any(|a| a == "--disable-slash-commands"));
    assert!(
        spec.env
            .iter()
            .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_AUTO_MEMORY" && v == "1")
    );
    assert!(spec.env.iter().any(|(k, v)| k == "DISABLE_AUTOUPDATER" && v == "1"));

    let allowed = vec!["sandbox".to_owned()];
    for builtin in ["Bash", "Read", "Edit", "Write", "Agent", "Task", "TodoWrite", "WebFetch"] {
        let decision = can_use_tool_decision(&json!({ "tool_name": builtin, "input": {} }), &allowed);
        assert_eq!(decision["behavior"], "deny", "{builtin}");
    }
    let mcp_decision = can_use_tool_decision(
        &json!({ "tool_name": "mcp__sandbox__read_file", "input": { "path": "a.rs" } }),
        &allowed,
    );
    assert_eq!(mcp_decision["behavior"], "allow");
}
