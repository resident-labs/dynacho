use std::collections::BTreeMap;

use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::manifest::NAMESPACE;
use crate::tunnel;

const CUSTOMIZERS_KEY: &str = "customizers";
const MAX_CAS_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CustomizerEntry {
    pub caller: String,
    pub service: String,
    pub method: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RegisterCustomizerReq {
    pub service: String,
    pub method: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReverseForwardSpec {
    pub name: String,
    pub local_addr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoxMountSpec {
    pub host_path: String,
    pub container_path: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BoxPluginSpec {
    pub wasm_path: String,
    #[serde(default)]
    pub configure_service: Option<String>,
    #[serde(default)]
    pub configure_method: Option<String>,
    #[serde(default)]
    pub configure_payload: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct BoxCustomization {
    #[serde(default)]
    pub reverse_forwards: Vec<ReverseForwardSpec>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub mounts: Vec<BoxMountSpec>,
    #[serde(default)]
    pub plugins: Vec<BoxPluginSpec>,
}

pub(crate) async fn register<H: Host>(
    host: &H,
    caller: Option<&str>,
    req: RegisterCustomizerReq,
) -> Result<Value, HostError> {
    let caller_id = require_caller(caller)?;
    let service = req.service.trim();
    let method = req.method.trim();
    if service.is_empty() || method.is_empty() {
        return Err(HostError::new(
            "invalid_customizer",
            "service and method must be non-empty",
        ));
    }
    let entry = CustomizerEntry {
        caller: caller_id.to_owned(),
        service: service.to_owned(),
        method: method.to_owned(),
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut entries, version) = load_customizers_versioned(host).await?;
        if entries.contains(&entry) {
            return Ok(json!({ "registered": true, "caller": caller_id }));
        }
        entries.push(entry.clone());
        if save_customizers_cas(host, &entries, version).await? {
            return Ok(json!({ "registered": true, "caller": caller_id }));
        }
    }
    Err(HostError::new(
        "cas_conflict",
        "too many concurrent customizer updates",
    ))
}

pub(crate) async fn unregister<H: Host>(
    host: &H,
    caller: Option<&str>,
    req: RegisterCustomizerReq,
) -> Result<Value, HostError> {
    let caller_id = require_caller(caller)?;
    let service = req.service.trim();
    let method = req.method.trim();
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut entries, version) = load_customizers_versioned(host).await?;
        let before = entries.len();
        entries.retain(|e| !(e.caller == caller_id && e.service == service && e.method == method));
        if entries.len() == before {
            return Ok(json!({ "unregistered": false }));
        }
        if save_customizers_cas(host, &entries, version).await? {
            return Ok(json!({ "unregistered": true }));
        }
    }
    Err(HostError::new(
        "cas_conflict",
        "too many concurrent customizer updates",
    ))
}

pub(crate) async fn collect<H: Host>(
    host: &H,
    session_id: &str,
    host_id: &str,
) -> BoxCustomization {
    let entries = load_customizers_versioned(host)
        .await
        .map(|(entries, _)| entries)
        .unwrap_or_default();
    let mut merged = BoxCustomization::default();
    let input = json!({ "session_id": session_id, "host_id": host_id });
    for entry in entries {
        let Ok(part) = call_json::<_, _, BoxCustomization>(host, &entry.service, &entry.method, &input).await else {
            continue;
        };
        merged.reverse_forwards.extend(part.reverse_forwards);
        merged.env.extend(part.env);
        merged.mounts.extend(part.mounts);
        merged.plugins.extend(part.plugins);
    }
    merged
}

pub(crate) fn extract_local_forwards(spec: &BoxCustomization) -> BTreeMap<String, u16> {
    let mut out = BTreeMap::new();
    for fwd in &spec.reverse_forwards {
        if let Some(port) = parse_local_port(&fwd.local_addr) {
            out.insert(fwd.name.clone(), port);
        }
    }
    out
}

pub(crate) fn resolve_forward_urls(
    spec: &BoxCustomization,
    remote_ports: &BTreeMap<String, u16>,
    is_ssh: bool,
) -> BTreeMap<String, String> {
    let mut urls = BTreeMap::new();
    for fwd in &spec.reverse_forwards {
        let resolved = if is_ssh {
            match remote_ports.get(&fwd.name) {
                Some(&remote_port) => tunnel::rewrite_loopback_url(&fwd.local_addr, remote_port)
                    .unwrap_or_else(|| format!("http://host.containers.internal:{remote_port}")),
                None => fwd.local_addr.clone(),
            }
        } else {
            match parse_local_port(&fwd.local_addr) {
                Some(port) => tunnel::rewrite_loopback_url(&fwd.local_addr, port)
                    .unwrap_or_else(|| format!("http://host.containers.internal:{port}")),
                None => fwd.local_addr.clone(),
            }
        };
        urls.insert(fwd.name.clone(), resolved);
    }
    urls
}

pub(crate) fn substitute_plugins(
    plugins: &[BoxPluginSpec],
    urls: &BTreeMap<String, String>,
) -> Vec<BoxPluginSpec> {
    plugins
        .iter()
        .map(|p| BoxPluginSpec {
            wasm_path: p.wasm_path.clone(),
            configure_service: p.configure_service.clone(),
            configure_method: p.configure_method.clone(),
            configure_payload: substitute_value(&p.configure_payload, urls),
        })
        .collect()
}

fn substitute_str(input: &str, urls: &BTreeMap<String, String>) -> String {
    let mut out = input.to_owned();
    for (name, url) in urls {
        let token = format!("{{{{forward:{name}}}}}");
        if out.contains(&token) {
            out = out.replace(&token, url);
        }
    }
    out
}

fn substitute_value(value: &Value, urls: &BTreeMap<String, String>) -> Value {
    match value {
        Value::String(s) => Value::String(substitute_str(s, urls)),
        Value::Array(items) => Value::Array(items.iter().map(|v| substitute_value(v, urls)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute_value(v, urls)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn parse_local_port(addr: &str) -> Option<u16> {
    if let Some((port, _)) = tunnel::parse_loopback_url(addr) {
        return Some(port);
    }
    let trimmed = addr.trim();
    let port_str = trimmed
        .strip_prefix("127.0.0.1:")
        .or_else(|| trimmed.strip_prefix("localhost:"))?;
    port_str.parse::<u16>().ok()
}

fn require_caller(caller: Option<&str>) -> Result<&str, HostError> {
    caller
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| {
            HostError::new(
                "forbidden",
                "caller identity is required to register a box customizer",
            )
        })
}

async fn load_customizers_versioned<H: Host>(
    host: &H,
) -> Result<(Vec<CustomizerEntry>, u64), HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: CUSTOMIZERS_KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let entries = match res.value {
        Some(val) => {
            serde_json::from_value(val).map_err(|err| HostError::new("decode", err.to_string()))?
        }
        None => Vec::new(),
    };
    Ok((entries, res.version))
}

async fn save_customizers_cas<H: Host>(
    host: &H,
    entries: &[CustomizerEntry],
    expected_version: u64,
) -> Result<bool, HostError> {
    let value = serde_json::to_value(entries)
        .map_err(|err| HostError::new("encode", err.to_string()))?;
    let req = KvBatchReq {
        ops: vec![KvBatchOp::Put {
            namespace: NAMESPACE.to_owned(),
            key: CUSTOMIZERS_KEY.to_owned(),
            value,
            expected_version: Some(expected_version),
        }],
    };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    Ok(res.applied)
}
