use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::model::{PollingPreset, UsageSettings, UsageSourceConfig};
use crate::poller;

pub(crate) const TOOL_NAME: &str = "model_usage";

const ACTIONS: [&str; 8] = [
    "list_sources",
    "get_snapshot",
    "add_source",
    "update_source",
    "remove_source",
    "get_settings",
    "set_settings",
    "refresh",
];

const DESCRIPTION: &str = "Inspect and configure model usage-window polling sources and cadence. Connected accounts from Settings > Accounts sync automatically with ids starting with 'account:'. Use list_sources and get_snapshot to inspect configured sources and their usage windows; a snapshot is an account-level estimate as of its last check, not a per-session allowance, and a stale or unsupported window is unknown. Use add_source or update_source with a source object (id, label, kind: codex | claude | open_code_go | open_code_workspace | grok | cursor | cli_proxy | mistral_vibe | http, enabled, endpoint, token, api_key, workspace_id, directory, plan) to manage standalone sources; omit token/api_key on update_source to keep stored credentials. Use remove_source with id to delete a source. Use get_settings or set_settings with preset (performance/fast, balanced, battery_saver/relaxed, manual, or custom with poll_interval_secs) to adjust polling cadence, and refresh (optionally with source_id) to poll now.";

#[derive(Debug, Deserialize)]
struct ToolArgs {
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    source_id: Option<String>,
    #[serde(default)]
    source: Option<UsageSourceConfig>,
    #[serde(default)]
    preset: Option<PollingPreset>,
    #[serde(default)]
    poll_interval_secs: Option<u64>,
}

pub(crate) fn tool_def() -> ToolDef {
    ToolDef {
        name: TOOL_NAME.to_owned(),
        description: DESCRIPTION.to_owned(),
        parameters: tool_parameters(),
    }
}

fn tool_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ACTIONS },
            "id": { "type": "string", "description": "remove_source: the source id to delete" },
            "source_id": { "type": "string", "description": "refresh: optional single source id to poll" },
            "source": {
                "type": "object",
                "description": "add_source / update_source: source configuration",
                "properties": {
                    "id": { "type": "string" },
                    "label": { "type": "string" },
                    "kind": {
                        "type": "string",
                        "enum": [
                            "codex",
                            "claude",
                            "open_code_go",
                            "open_code_workspace",
                            "grok",
                            "cursor",
                            "cli_proxy",
                            "mistral_vibe",
                            "http"
                        ]
                    },
                    "enabled": { "type": "boolean" },
                    "endpoint": { "type": "string" },
                    "token": { "type": "string" },
                    "api_key": { "type": "string" },
                    "workspace_id": { "type": "string" },
                    "directory": { "type": "string" },
                    "plan": { "type": "string" }
                },
                "required": ["id", "kind"]
            },
            "preset": {
                "type": "string",
                "enum": ["performance", "fast", "balanced", "battery_saver", "relaxed", "manual", "custom"]
            },
            "poll_interval_secs": { "type": "integer", "minimum": 0 }
        },
        "required": ["action"]
    })
}

pub(crate) async fn register<H: Host>(host: &H) {
    let req = RegisterToolReq {
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        def: tool_def(),
    };
    if let Ok(input) = encode(&req) {
        let _ = host.call(services::TOOLS, "register_tool", input).await;
    }
}

pub(crate) async fn unregister<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn invoke<H: Host>(
    host: &H,
    gate: &Gate,
    req: InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let outcome = match req.tool_name.as_str() {
        TOOL_NAME => run_action(host, gate, req.arguments).await,
        other => Err(HostError::new(
            "unknown_tool",
            format!("unsupported tool '{other}'"),
        )),
    };
    Ok(match outcome {
        Ok((action, output)) => tool_result(true, format!("model_usage {action} ok"), output.to_string()),
        Err(err) => tool_result(false, format!("error [{}]", err.code), err.message),
    })
}

async fn run_action<H: Host>(
    host: &H,
    gate: &Gate,
    arguments: Value,
) -> Result<(String, Value), HostError> {
    let args: ToolArgs = decode(arguments)?;
    let output = match args.action.as_str() {
        "list_sources" => api::list_sources(host).await?,
        "get_snapshot" => api::get_snapshot(host).await?,
        "add_source" => {
            let source = require_source(args.source)?;
            api::upsert_source(host, gate, source, false).await?
        }
        "update_source" => {
            let source = require_source(args.source)?;
            api::upsert_source(host, gate, source, true).await?
        }
        "remove_source" => {
            let id = require_id(args.id.or(args.source_id))?;
            api::remove_source_by_id(host, gate, &id).await?
        }
        "get_settings" => encode(&poller::load_settings(host).await?)?,
        "set_settings" => {
            let settings = build_settings(host, args.preset, args.poll_interval_secs).await?;
            api::set_settings(host, gate, settings).await?
        }
        "refresh" => {
            let input = json!({ "source_id": args.source_id.or(args.id) });
            api::refresh(host, gate, input).await?
        }
        other => {
            return Err(HostError::new(
                "unknown_action",
                format!(
                    "unknown action '{other}'; use one of {}",
                    ACTIONS.join(", ")
                ),
            ));
        }
    };
    Ok((args.action, output))
}

async fn build_settings<H: Host>(
    host: &H,
    preset: Option<PollingPreset>,
    poll_interval_secs: Option<u64>,
) -> Result<UsageSettings, HostError> {
    let mut current = poller::load_settings(host).await?;
    if let Some(preset) = preset {
        current.preset = preset;
    }
    if let Some(secs) = poll_interval_secs {
        current.poll_interval_secs = secs;
        if preset.is_none() {
            current.preset = PollingPreset::Custom;
        }
    }
    Ok(current)
}

fn require_source(source: Option<UsageSourceConfig>) -> Result<UsageSourceConfig, HostError> {
    source.ok_or_else(|| HostError::new("invalid_input", "this action requires a source object"))
}

fn require_id(id: Option<String>) -> Result<String, HostError> {
    id.map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostError::new("invalid_input", "this action requires id"))
}

fn tool_result(ok: bool, summary: String, output: String) -> InvokeToolRes {
    InvokeToolRes {
        ok,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code: None,
    }
}
