use std::fs;
use std::path::Path;

use serde_json::json;

use crate::host::HostError;

pub const APP_DATA_DIR: &str = "antigravity-acp";
pub const DYNA_AGENT_NAME: &str = "dyna";
pub const BROWSER_NOOP: &str = "'/bin/sh' '-c' 'exit 0' '--' '%s'";
pub const SSH_CONNECTION_FALLBACK: &str = "127.0.0.1 0 127.0.0.1 0";
const DYNA_AGENT_MD: &str = "---\n\
name: dyna\n\
description: Dyna session agent with built-in local tools removed\n\
excludeDefaultComponents: true\n\
inheritCustomizations: false\n\
inheritMcp: true\n\
tools: []\n\
skills: []\n\
plugins: []\n\
---\n";

const DROPPED_ENV: [&str; 25] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "DYNA_ALLOWED_MCP_SERVERS",
    "BROWSER",
    "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
    "TMPDIR",
    "HOME",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

pub fn acp_args(account_dir: &Path, extra: &[&str]) -> Vec<String> {
    let mut args = vec!["acp".to_owned()];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.push("--gemini-dir".to_owned());
    args.push(account_dir.to_string_lossy().into_owned());
    args.push("--app-data-dir".to_owned());
    args.push(APP_DATA_DIR.to_owned());
    args.push("--include-default-customizations=false".to_owned());
    args.push("--disable-telemetry".to_owned());
    args
}

pub fn write_account_config(
    account_dir: &Path,
    hook_binary: &str,
    allowed_mcp_servers: &[String],
) -> Result<(), HostError> {
    let config_dir = account_dir.join("config");
    let agents_dir = config_dir.join("agents");
    let app_dir = account_dir.join(APP_DATA_DIR);
    ensure_dir(&config_dir)?;
    ensure_dir(&agents_dir)?;
    ensure_dir(&app_dir)?;
    let hooks = json!({
        "dyna-deny-builtins": {
            "PreToolUse": [
                {
                    "matcher": "*",
                    "hooks": [
                        {
                            "type": "command",
                            "command": hook_binary,
                        }
                    ]
                }
            ]
        }
    });
    let mut allow: Vec<String> = allowed_mcp_servers
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .map(|name| format!("mcp({name}/*)"))
        .collect();
    if allow.is_empty() {
        allow.push("mcp(sandbox/*)".to_owned());
    }
    let settings = json!({
        "agentMode": "",
        "toolPermission": "strict",
        "allowNonWorkspaceAccess": false,
        "disableSlashCommands": true,
        "permissions": {
            "deny": [
                "read_file(*)",
                "write_file(*)",
                "command(*)",
                "read_url(*)",
                "execute_url(*)",
                "download_url(*)"
            ],
            "allow": allow
        }
    });
    fs::write(agents_dir.join(format!("{DYNA_AGENT_NAME}.md")), DYNA_AGENT_MD)
        .map_err(|err| HostError::new("agy_config", err.to_string()))?;
    write_json(&config_dir.join("hooks.json"), &hooks)?;
    write_json(&app_dir.join("settings.json"), &settings)
}

pub fn build_clean_env(
    base_env: &[(String, String)],
    account_dir: &Path,
    tmp_dir: &Path,
    strip_display: bool,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    let mut has_ssh = false;
    for (key, value) in base_env {
        let upper = key.to_ascii_uppercase();
        if DROPPED_ENV.contains(&upper.as_str()) {
            continue;
        }
        if strip_display && matches!(upper.as_str(), "DISPLAY" | "WAYLAND_DISPLAY") {
            continue;
        }
        if upper == "SSH_CONNECTION" && !value.trim().is_empty() {
            has_ssh = true;
        }
        env.push((key.clone(), value.clone()));
    }
    let acct = account_dir.to_string_lossy().into_owned();
    let tmp = tmp_dir.to_string_lossy().into_owned();
    env.push(("HOME".to_owned(), acct.clone()));
    env.push(("GEMINI_HOME".to_owned(), acct));
    env.push(("AGY_ACP_FORCE_FILE_STORAGE".to_owned(), "1".to_owned()));
    env.push(("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "true".to_owned()));
    env.push(("BROWSER".to_owned(), BROWSER_NOOP.to_owned()));
    env.push(("PYTHONUNBUFFERED".to_owned(), "1".to_owned()));
    env.push(("TMPDIR".to_owned(), tmp));
    if !has_ssh {
        env.push((
            "SSH_CONNECTION".to_owned(),
            SSH_CONNECTION_FALLBACK.to_owned(),
        ));
    }
    env
}

fn ensure_dir(path: &Path) -> Result<(), HostError> {
    fs::create_dir_all(path).map_err(|err| HostError::new("agy_config", err.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_json(path: &Path, value: &serde_json::Value) -> Result<(), HostError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| HostError::new("agy_config", err.to_string()))?;
    fs::write(path, bytes).map_err(|err| HostError::new("agy_config", err.to_string()))
}
