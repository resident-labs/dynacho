use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::host::{HostError, random_hex};

pub const CREDENTIALS_FILE: &str = ".credentials.json";
pub const CLAUDE_STATE_FILE: &str = ".claude.json";
pub const SETTINGS_FILE: &str = "settings.json";
pub const MCP_CONFIG_FILE: &str = "mcp.json";
pub const SYSTEM_PROMPT_FILE: &str = "system-prompt.txt";
pub const BROWSER_NOOP: &str = "'/bin/sh' '-c' 'exit 0' '--' '%s'";
pub const DEFAULT_SYSTEM_PROMPT: &str =
    "Built-in tools are disabled. Use only the sandbox and configured MCP tools.";

const DROPPED_ENV: [&str; 31] = [
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "ELECTRON_RUN_AS_NODE",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CONFIG_DIR",
    "HOME",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
    "DISABLE_AUTOUPDATER",
    "DISABLE_TELEMETRY",
    "DISABLE_ERROR_REPORTING",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "BROWSER",
    "TMPDIR",
];

pub enum SessionArg<'a> {
    New(&'a str),
    Resume(&'a str),
}

pub fn stream_args(
    mcp_config_path: &Path,
    system_prompt_path: &Path,
    model: &str,
    session: SessionArg<'_>,
    use_strict_mcp: bool,
) -> Vec<String> {
    let mut args = vec![
        "--print".to_owned(),
        "--input-format".to_owned(),
        "stream-json".to_owned(),
        "--output-format".to_owned(),
        "stream-json".to_owned(),
        "--verbose".to_owned(),
        "--include-partial-messages".to_owned(),
        "--tools".to_owned(),
        String::new(),
        "--setting-sources".to_owned(),
        String::new(),
        "--disable-slash-commands".to_owned(),
        "--permission-mode".to_owned(),
        "bypassPermissions".to_owned(),
        "--allow-dangerously-skip-permissions".to_owned(),
    ];
    if use_strict_mcp {
        args.push("--strict-mcp-config".to_owned());
    }
    args.push("--mcp-config".to_owned());
    args.push(mcp_config_path.to_string_lossy().into_owned());
    args.push("--system-prompt-file".to_owned());
    args.push(system_prompt_path.to_string_lossy().into_owned());
    if !model.trim().is_empty() {
        args.push("--model".to_owned());
        args.push(model.trim().to_owned());
    }
    match session {
        SessionArg::New(id) => {
            args.push("--session-id".to_owned());
            args.push(id.to_owned());
        }
        SessionArg::Resume(id) => {
            args.push("--resume".to_owned());
            args.push(id.to_owned());
        }
    }
    args
}

pub fn extract_session_id_from_args(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--session-id" || arg == "--resume" {
            return iter.next().cloned();
        }
    }
    None
}

pub fn has_managed_mcp_config() -> bool {
    let path = if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-mcp.json"
    } else if cfg!(target_os = "windows") {
        "C:\\Program Files\\ClaudeCode\\managed-mcp.json"
    } else {
        "/etc/claude-code/managed-mcp.json"
    };
    Path::new(path).exists()
}

pub fn write_account_settings(account_dir: &Path) -> Result<(), HostError> {
    ensure_private_dir(account_dir)?;
    let settings = json!({
        "includeCoAuthoredBy": false,
        "autoUpdatesChannel": "disabled"
    });
    let bytes = serde_json::to_vec_pretty(&settings)
        .map_err(|err| HostError::new("claude_config", err.to_string()))?;
    write_atomic_private(&account_dir.join(SETTINGS_FILE), &bytes)
}

pub fn write_session_mcp_config(
    session_dir: &Path,
    mcp_servers: &[Value],
) -> Result<PathBuf, HostError> {
    ensure_private_dir(session_dir)?;
    let mut servers = Map::new();
    for spec in mcp_servers {
        let Some(name) = spec.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = spec.get("url").and_then(Value::as_str) else {
            continue;
        };
        let server_type = spec
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("http");
        let mut headers = Map::new();
        if let Some(list) = spec.get("headers").and_then(Value::as_array) {
            for item in list {
                if let (Some(k), Some(v)) = (
                    item.get("name").and_then(Value::as_str),
                    item.get("value").and_then(Value::as_str),
                ) {
                    headers.insert(k.to_owned(), Value::String(v.to_owned()));
                }
            }
        }
        servers.insert(
            name.to_owned(),
            json!({
                "type": server_type,
                "url": url,
                "headers": headers,
            }),
        );
    }
    let payload = json!({ "mcpServers": servers });
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|err| HostError::new("claude_config", err.to_string()))?;
    let path = session_dir.join(MCP_CONFIG_FILE);
    write_atomic_private(&path, &bytes)?;
    Ok(path)
}

pub fn write_session_system_prompt(
    session_dir: &Path,
    system_prompt: &str,
) -> Result<PathBuf, HostError> {
    ensure_private_dir(session_dir)?;
    let trimmed = system_prompt.trim();
    let content = if trimmed.is_empty() {
        DEFAULT_SYSTEM_PROMPT
    } else {
        trimmed
    };
    let path = session_dir.join(SYSTEM_PROMPT_FILE);
    write_atomic_private(&path, content.as_bytes())?;
    Ok(path)
}

pub fn cleanup_session_files(session_dir: &Path) {
    let _ = fs::remove_file(session_dir.join(MCP_CONFIG_FILE));
    let _ = fs::remove_file(session_dir.join(SYSTEM_PROMPT_FILE));
}

pub fn build_clean_env(
    base_env: &[(String, String)],
    account_dir: &Path,
    tmp_dir: &Path,
    strip_display: bool,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for (key, value) in base_env {
        let upper = key.to_ascii_uppercase();
        if DROPPED_ENV.contains(&upper.as_str()) {
            continue;
        }
        if strip_display && matches!(upper.as_str(), "DISPLAY" | "WAYLAND_DISPLAY") {
            continue;
        }
        env.push((key.clone(), value.clone()));
    }
    let acct = account_dir.to_string_lossy().into_owned();
    let tmp = tmp_dir.to_string_lossy().into_owned();
    env.push(("HOME".to_owned(), acct.clone()));
    env.push(("CLAUDE_CONFIG_DIR".to_owned(), acct));
    env.push(("CLAUDE_CODE_ENTRYPOINT".to_owned(), "dynacho".to_owned()));
    env.push(("DISABLE_AUTOUPDATER".to_owned(), "1".to_owned()));
    env.push(("DISABLE_TELEMETRY".to_owned(), "1".to_owned()));
    env.push(("DISABLE_ERROR_REPORTING".to_owned(), "1".to_owned()));
    env.push((
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY".to_owned(),
        "1".to_owned(),
    ));
    env.push((
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
        "1".to_owned(),
    ));
    env.push(("BROWSER".to_owned(), BROWSER_NOOP.to_owned()));
    env.push(("TMPDIR".to_owned(), tmp));
    env
}

pub fn apply_narrow_env(env: &mut Vec<(String, String)>) {
    env.retain(|(key, _)| !key.eq_ignore_ascii_case("ENABLE_CLAUDEAI_MCP_SERVERS"));
    env.push(("ENABLE_CLAUDEAI_MCP_SERVERS".to_owned(), "false".to_owned()));
}

pub fn generate_uuid_v4() -> Result<String, HostError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| HostError::new("rng_error", err.to_string()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), HostError> {
    fs::create_dir_all(path).map_err(|err| HostError::new("claude_config", err.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), HostError> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".tmp-{}", random_hex(6)?));
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|err| HostError::new("claude_config", err.to_string()))?;
    if let Err(err) = file.write_all(bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(HostError::new("claude_config", err.to_string()));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(HostError::new("claude_config", err.to_string()));
    }
    Ok(())
}
