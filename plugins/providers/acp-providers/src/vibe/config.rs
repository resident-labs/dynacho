use std::fs;
use std::path::Path;

use crate::host::{HostError, random_hex};

pub const DYNA_AGENT_NAME: &str = "dyna";
pub const DYNA_AGENT_INSTRUCTIONS: &str =
    "Built-in file, shell, and local tools are disabled. Use only the sandbox and configured MCP tools.";

pub const DISABLED_TOOLS: [&str; 31] = [
    "read_file",
    "write_file",
    "edit",
    "bash",
    "powershell",
    "git_bash",
    "file_system",
    "sleep",
    "run_typescript",
    "unified_harness_scratchpad",
    "skill",
    "todo",
    "scratchpad",
    "cron",
    "start_session",
    "enter_worktree",
    "list_projects",
    "move_to_project",
    "list_sessions",
    "read_session",
    "send_to_session",
    "archive_sessions",
    "restore_sessions",
    "rename_session",
    "mark_sessions_seen",
    "pin_sessions",
    "request_answer",
    "get_goal",
    "create_goal",
    "update_goal",
    "ask_user_question",
];

const DROPPED_ENV: [&str; 9] = [
    "MISTRAL_API_KEY",
    "VIBE_HOME",
    "HOME",
    "TMPDIR",
    "VIBE_TEST_DISABLE_KEYRING",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

pub fn enabled_tool_patterns(allowed_mcp_servers: &[String]) -> Vec<String> {
    let mut patterns = vec!["mcp_*".to_owned()];
    let mut added_server = false;
    for server in allowed_mcp_servers {
        let trimmed = server.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pattern = format!("{trimmed}_*");
        if !patterns.iter().any(|existing| existing == &pattern) {
            patterns.push(pattern);
            added_server = true;
        }
    }
    if !added_server {
        patterns.push("sandbox_*".to_owned());
    }
    patterns
}

fn toml_string_array(items: &[String]) -> String {
    items
        .iter()
        .map(|item| toml_basic_string(item))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn render_config_toml(allowed_mcp_servers: &[String]) -> String {
    let enabled = toml_string_array(&enabled_tool_patterns(allowed_mcp_servers));
    let disabled = DISABLED_TOOLS
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "enable_telemetry = false\n\
         enable_update_checks = false\n\
         enable_auto_update = false\n\
         enable_notifications = false\n\
         enable_connectors = false\n\
         experimental_enable_document_library_connector = false\n\
         experimental_enable_mistral_mcp_connector = false\n\
         enable_subagents = false\n\
         enable_background_processes = false\n\
         include_project_context = false\n\
         enable_file_autocomplete = false\n\
         enable_pr_monitoring = false\n\
         include_commit_signature = false\n\
         auto_worktree = false\n\
         outside_workdir = \"deny\"\n\
         default_approval_policy = \"auto-approve\"\n\
         bypass_tool_permissions = true\n\
         default_agent = \"{DYNA_AGENT_NAME}\"\n\
         enabled_agents = [\"{DYNA_AGENT_NAME}\", \"{DYNA_AGENT_NAME}-*\"]\n\
         disabled_skills = [\"*\"]\n\
         experimental_enable_registry_skills = false\n\
         disabled_plugins = [\"*\"]\n\
         experimental_enable_remote_plugins = false\n\
         enabled_tools = [{enabled}]\n\
         disabled_tools = [{disabled}]\n"
    )
}

pub fn session_agent_name(session_id: &str) -> String {
    let suffix: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if suffix.is_empty() {
        DYNA_AGENT_NAME.to_owned()
    } else {
        format!("{DYNA_AGENT_NAME}-{suffix}")
    }
}

pub fn render_agent_toml(allowed_mcp_servers: &[String]) -> String {
    let enabled = toml_string_array(&enabled_tool_patterns(allowed_mcp_servers));
    format!(
        "instructions = {}\nenabled_tools = [{enabled}]\n",
        toml_basic_string(DYNA_AGENT_INSTRUCTIONS)
    )
}

pub fn render_session_agent_toml(system_prompt: &str, allowed_mcp_servers: &[String]) -> String {
    let trimmed = system_prompt.trim();
    let instructions = if trimmed.is_empty() {
        DYNA_AGENT_INSTRUCTIONS.to_owned()
    } else {
        format!("{trimmed}\n\n{DYNA_AGENT_INSTRUCTIONS}")
    };
    let enabled = toml_string_array(&enabled_tool_patterns(allowed_mcp_servers));
    format!(
        "instructions = {}\nenabled_tools = [{enabled}]\n",
        toml_basic_string(&instructions)
    )
}

pub fn write_account_config(
    account_dir: &Path,
    allowed_mcp_servers: &[String],
) -> Result<(), HostError> {
    let agents_dir = account_dir.join("agents");
    ensure_private_dir(account_dir)?;
    ensure_private_dir(&agents_dir)?;
    write_atomic(
        &account_dir.join("config.toml"),
        &render_config_toml(allowed_mcp_servers),
    )?;
    write_atomic(
        &agents_dir.join(format!("{DYNA_AGENT_NAME}.toml")),
        &render_agent_toml(allowed_mcp_servers),
    )
}

pub fn write_session_agent(
    account_dir: &Path,
    session_id: &str,
    system_prompt: &str,
    allowed_mcp_servers: &[String],
) -> Result<String, HostError> {
    let agents_dir = account_dir.join("agents");
    ensure_private_dir(account_dir)?;
    ensure_private_dir(&agents_dir)?;
    let agent_name = session_agent_name(session_id);
    write_atomic(
        &agents_dir.join(format!("{agent_name}.toml")),
        &render_session_agent_toml(system_prompt, allowed_mcp_servers),
    )?;
    Ok(agent_name)
}

fn toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn write_atomic(path: &Path, content: &str) -> Result<(), HostError> {
    if fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".tmp-{}", random_hex(6)?));
    fs::write(&tmp, content).map_err(|err| HostError::new("vibe_config", err.to_string()))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(HostError::new("vibe_config", err.to_string()));
    }
    Ok(())
}

pub fn build_clean_env(
    base_env: &[(String, String)],
    account_dir: &Path,
    tmp_dir: &Path,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for (key, value) in base_env {
        let upper = key.to_ascii_uppercase();
        if DROPPED_ENV.contains(&upper.as_str()) {
            continue;
        }
        env.push((key.clone(), value.clone()));
    }
    let home = account_dir.to_string_lossy().into_owned();
    let tmp = tmp_dir.to_string_lossy().into_owned();
    env.push(("VIBE_HOME".to_owned(), home.clone()));
    env.push(("HOME".to_owned(), home));
    env.push(("VIBE_TEST_DISABLE_KEYRING".to_owned(), "1".to_owned()));
    env.push(("TMPDIR".to_owned(), tmp));
    env
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), HostError> {
    fs::create_dir_all(path).map_err(|err| HostError::new("vibe_config", err.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}
