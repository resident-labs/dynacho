use std::collections::HashSet;

use nacho_contracts::projects::{
    GetSessionProjectReq, ListSessionProjectsRes, LocalFsReadReq, LocalFsReadRes, SessionProjectRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SYSTEM_PROMPT_PRIORITY};
use crate::models::{AgentsMdConfig, SystemPromptPayload, SystemPromptSection};

pub(crate) const NAMESPACE: &str = "dyna_agents_md";
pub(crate) const KEY_CONFIG: &str = "config";

pub(crate) async fn apply_mount_config<H: Host + ?Sized>(host: &H, raw: Value) {
    let Value::Object(map) = &raw else {
        return;
    };
    if map.is_empty() {
        return;
    }
    let Ok(config) = serde_json::from_value::<AgentsMdConfig>(raw) else {
        return;
    };
    let Ok(value) = encode(&config) else {
        return;
    };
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: KEY_CONFIG.to_owned(),
        value,
    };
    let _ = call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await;
}

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(input)?;
    let config = load_config(host).await;
    let sources = collect_paths(host, &payload.session_id, &config).await;
    let mut blocks = Vec::new();
    for (source, path) in sources {
        if let Some(content) = read_file(host, &path).await {
            let trimmed = content.trim();
            if trimmed.is_empty() {
                continue;
            }
            let capped = truncate_utf8_bytes(trimmed, config.max_bytes_per_file);
            blocks.push(format!(
                "<project_instructions source=\"{source}\">\n{capped}\n</project_instructions>"
            ));
        }
    }
    if !blocks.is_empty() {
        payload.sections.push(SystemPromptSection {
            id: ID.to_owned(),
            priority: SYSTEM_PROMPT_PRIORITY,
            content: blocks.join("\n\n"),
        });
    }
    encode(&payload)
}

async fn load_config<H: Host + ?Sized>(host: &H) -> AgentsMdConfig {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: KEY_CONFIG.to_owned(),
    };
    call_json::<_, _, KvGetRes>(host, services::STORAGE, "kv_get", &req)
        .await
        .ok()
        .and_then(|res| res.value)
        .and_then(|val| serde_json::from_value::<AgentsMdConfig>(val).ok())
        .unwrap_or_default()
}

async fn collect_paths<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    config: &AgentsMdConfig,
) -> Vec<(&'static str, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in &config.extra_paths {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            out.push(("standing", trimmed.to_owned()));
        }
    }
    if let Some(project_root) = session_project_root(host, session_id).await {
        let candidate = join_agents_md(&project_root);
        if seen.insert(candidate.clone()) {
            out.push(("project", candidate));
        }
    }
    out
}

async fn session_project_root<H: Host + ?Sized>(host: &H, session_id: &str) -> Option<String> {
    let bound: ListSessionProjectsRes =
        call_json(host, services::PROJECTS, "list_session_projects", &Value::Null)
            .await
            .ok()?;
    if !bound.assignments.contains_key(session_id) {
        return None;
    }
    let req = GetSessionProjectReq {
        session_id: session_id.to_owned(),
        explicit_only: false,
    };
    let res: SessionProjectRes =
        call_json(host, services::PROJECTS, "get_session_project", &req)
            .await
            .ok()?;
    res.project.map(|p| p.root_path)
}

fn join_agents_md(root: &str) -> String {
    let trimmed = root.trim_end_matches('/');
    if trimmed.is_empty() {
        "/AGENTS.md".to_owned()
    } else {
        format!("{trimmed}/AGENTS.md")
    }
}

async fn read_file<H: Host + ?Sized>(host: &H, full_path: &str) -> Option<String> {
    let (root, path) = split_root_and_name(full_path)?;
    let req = LocalFsReadReq {
        root,
        path,
        start_line: None,
        end_line: None,
        full: true,
    };
    let res: LocalFsReadRes = call_json(host, services::FS_LOCAL, "read", &req)
        .await
        .ok()?;
    Some(res.content)
}

fn split_root_and_name(full_path: &str) -> Option<(String, String)> {
    let idx = full_path.rfind('/')?;
    let name = &full_path[idx + 1..];
    if name.is_empty() {
        return None;
    }
    let root = if idx == 0 {
        "/".to_owned()
    } else {
        full_path[..idx].to_owned()
    };
    Some((root, name.to_owned()))
}

pub(crate) fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
