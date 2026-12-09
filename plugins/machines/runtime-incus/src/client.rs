use std::collections::BTreeMap;

use base64::Engine as _;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::IncusRuntimeConfig;
use crate::exec_output::{self, CAPTURE_FAILURE, Capture};
use crate::host::{Host, HostError, call_json};
use crate::manifest::DEFAULT_OPERATION_TIMEOUT_SECS;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct IncusInstance {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, rename = "type")]
    pub instance_type: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub created_at: String,
}

impl IncusInstance {
    pub(crate) fn has_identity(&self, name: &str) -> bool {
        self.name == name
            && !self.created_at.trim().is_empty()
            && self.created_at != "0001-01-01T00:00:00Z"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct IncusExecRes {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Deserialize)]
struct IncusEnvelope {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    operation: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    metadata: Value,
}

#[derive(Debug, Deserialize)]
struct OperationMeta {
    #[serde(default)]
    id: String,
    #[serde(default)]
    err: String,
}

pub(crate) fn instance_name_for_session(session_id: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in session_id.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            last_dash = false;
        } else if !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let hash = fnv1a_hex(session_id);
    let prefix = if trimmed.is_empty() { "s" } else { trimmed };
    let max_prefix = 63usize.saturating_sub("nacho-".len() + 1 + hash.len());
    let clipped = prefix
        .get(..prefix.len().min(max_prefix))
        .unwrap_or(prefix)
        .trim_end_matches('-');
    let body = if clipped.is_empty() { "s" } else { clipped };
    format!("nacho-{body}-{hash}")
}

pub(crate) async fn create_instance<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<(), HostError> {
    let instance_type = if config.vm {
        "virtual-machine"
    } else {
        "container"
    };
    let source = build_instance_source(config);
    let limits = build_instance_limits(config);
    let body = json!({
        "name": name,
        "type": instance_type,
        "profiles": [config.profile],
        "config": limits,
        "start": true,
        "source": source,
    });
    let path = with_project("/1.0/instances", &config.project);
    let env = send_incus_envelope(host, config, "POST", &path, Some(&body)).await?;
    confirm_instance_operation(host, config, env, "creation").await
}

pub(crate) async fn ensure_workspace_dir<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<(), HostError> {
    let dir = config.workspace_dir.as_str();
    if dir == "/" {
        return Ok(());
    }
    let cmd = format!("mkdir -p -- {}", crate::tools::shell_quote(dir));
    let res = exec_command(host, config, name, &cmd, "/").await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "incus_workspace",
            format!(
                "failed to create workspace directory {dir}: {}",
                res.stderr.trim()
            ),
        ));
    }
    Ok(())
}

pub(crate) async fn get_instance<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<Option<IncusInstance>, HostError> {
    let path = with_project(&format!("/1.0/instances/{name}"), &config.project);
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "GET",
            path: &path,
            headers: BTreeMap::new(),
            body: None,
        },
    )
    .await?;
    if resp.status == 404 {
        return Ok(None);
    }
    ensure_ok(&path, &resp)?;
    let env = parse_envelope(&resp.body)?;
    let instance: IncusInstance = serde_json::from_value(env.metadata)
        .map_err(|err| HostError::new("incus_decode", err.to_string()))?;
    Ok(Some(instance))
}

pub(crate) async fn list_instances<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
) -> Result<Vec<IncusInstance>, HostError> {
    let path = with_query(
        "/1.0/instances",
        &[("project", config.project.as_str()), ("recursion", "1")],
    );
    let meta = send_incus_json(host, config, "GET", &path, None).await?;
    serde_json::from_value(meta).map_err(|err| HostError::new("incus_decode", err.to_string()))
}

pub(crate) async fn start_instance<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<(), HostError> {
    set_instance_state(host, config, name, "start").await
}

pub(crate) async fn stop_instance<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<(), HostError> {
    set_instance_state(host, config, name, "stop").await
}

pub(crate) async fn delete_instance<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<(), HostError> {
    let path = with_project(&format!("/1.0/instances/{name}"), &config.project);
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "DELETE",
            path: &path,
            headers: BTreeMap::new(),
            body: None,
        },
    )
    .await?;
    if resp.status == 404 {
        return Ok(());
    }
    ensure_ok(&path, &resp)?;
    let env = parse_envelope(&resp.body)?;
    confirm_instance_operation(host, config, env, "deletion").await
}

pub(crate) async fn has_snapshots<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<bool, HostError> {
    let path = with_project(&format!("/1.0/instances/{name}/snapshots"), &config.project);
    let meta = send_incus_json(host, config, "GET", &path, None).await?;
    let snapshots: Vec<String> = serde_json::from_value(meta)
        .map_err(|err| HostError::new("incus_decode", err.to_string()))?;
    Ok(!snapshots.is_empty())
}

pub(crate) async fn create_snapshot<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    instance_name: &str,
    snapshot_name: &str,
) -> Result<(), HostError> {
    let path = with_project(
        &format!("/1.0/instances/{instance_name}/snapshots"),
        &config.project,
    );
    let body = json!({
        "name": snapshot_name,
        "stateful": false,
    });
    let _ = send_incus_json(host, config, "POST", &path, Some(&body)).await?;
    Ok(())
}

pub(crate) const ERR_OPERATION_UNCONFIRMED: &str = "incus_operation_unconfirmed";
pub(crate) const ERR_INSTANCE_UNAVAILABLE: &str = "incus_instance_unavailable";

pub(crate) async fn exec_command<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
    command: &str,
    cwd: &str,
) -> Result<IncusExecRes, HostError> {
    let capture = Capture::new(command)?;
    let path = with_project(&format!("/1.0/instances/{name}/exec"), &config.project);
    let body = json!({
        "command": ["sh", "-c", capture.command],
        "cwd": cwd,
        "environment": {},
        "wait-for-websocket": false,
        "record-output": false,
        "interactive": false,
    });
    let serialized = serde_json::to_string(&body)
        .map_err(|err| HostError::new("serialize", err.to_string()))?;
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "POST",
            path: &path,
            headers,
            body: Some(serialized),
        },
    )
    .await?;
    if is_pre_exec_instance_unavailable(&resp) {
        return Err(HostError::new(
            ERR_INSTANCE_UNAVAILABLE,
            format!("Incus instance {name} is unavailable (HTTP {})", resp.status),
        ));
    }
    ensure_ok(&path, &resp)?;
    let env = parse_envelope(&resp.body)?;
    let meta = finish_envelope(host, config, env).await?;
    ensure_exec_capture_published(&meta)?;
    let path = with_query(
        &format!("/1.0/instances/{name}/files"),
        &[("path", &capture.result_path), ("project", &config.project)],
    );
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "GET",
            path: &path,
            headers: BTreeMap::from([("range".to_owned(), Capture::range())]),
            body: None,
        },
    )
    .await?;
    exec_output::decode(&resp)
}

fn is_pre_exec_instance_unavailable(resp: &HttpResponse) -> bool {
    (resp.status == 400 && has_incus_error(resp, "Instance is not running"))
        || is_instance_not_found(resp)
}

pub(crate) fn is_instance_not_found(resp: &HttpResponse) -> bool {
    resp.status == 404 && has_incus_error(resp, "Instance not found")
}

fn has_incus_error(resp: &HttpResponse, expected: &str) -> bool {
    parse_envelope(&resp.body)
        .is_ok_and(|envelope| envelope.kind == "error" && envelope.error == expected)
}

pub(crate) async fn read_file<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
    file_path: &str,
) -> Result<String, HostError> {
    let path = with_query(
        &format!("/1.0/instances/{name}/files"),
        &[("path", file_path), ("project", config.project.as_str())],
    );
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "GET",
            path: &path,
            headers: BTreeMap::new(),
            body: None,
        },
    )
    .await?;
    ensure_ok(&path, &resp)?;
    Ok(decode_http_body(&resp))
}

pub(crate) async fn write_file<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
    file_path: &str,
    content: &str,
) -> Result<(), HostError> {
    let path = with_query(
        &format!("/1.0/instances/{name}/files"),
        &[("path", file_path), ("project", config.project.as_str())],
    );
    let mut headers = BTreeMap::new();
    headers.insert("x-incus-type".to_owned(), "file".to_owned());
    headers.insert("x-incus-write".to_owned(), "overwrite".to_owned());
    headers.insert("x-incus-mode".to_owned(), "0644".to_owned());
    headers.insert("content-type".to_owned(), "application/octet-stream".to_owned());
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "POST",
            path: &path,
            headers,
            body: Some(content.to_owned()),
        },
    )
    .await?;
    ensure_ok(&path, &resp)
}

async fn set_instance_state<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
    action: &str,
) -> Result<(), HostError> {
    let path = with_project(&format!("/1.0/instances/{name}/state"), &config.project);
    let body = json!({
        "action": action,
        "timeout": 30,
        "force": false,
    });
    let env = send_incus_envelope(host, config, "PUT", &path, Some(&body)).await?;
    confirm_instance_operation(host, config, env, action).await
}

fn build_instance_limits(config: &IncusRuntimeConfig) -> BTreeMap<String, String> {
    let mut limits = BTreeMap::new();
    let cpus = config.cpu_milli.div_ceil(1_000).max(1);
    limits.insert("limits.cpu".to_owned(), cpus.to_string());
    limits.insert("limits.memory".to_owned(), format!("{}MiB", config.memory_mb));
    if !config.vm {
        limits.insert("limits.processes".to_owned(), config.pids.to_string());
    }
    limits
}

fn build_instance_source(config: &IncusRuntimeConfig) -> Value {
    if let Some(source) = config
        .base_snapshot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return json!({
            "type": "copy",
            "source": source,
            "instance_only": false,
        });
    }
    let image = config.image.trim();
    if let Some(alias) = image.strip_prefix("local:").map(str::trim).filter(|s| !s.is_empty()) {
        return json!({
            "type": "image",
            "alias": alias,
        });
    }
    if let Some((registry, rest)) = split_oci_registry(image) {
        return json!({
            "type": "image",
            "protocol": "oci",
            "server": format!("https://{registry}"),
            "alias": rest,
        });
    }
    json!({
        "type": "image",
        "protocol": "oci",
        "server": config.image_server.trim(),
        "alias": image,
    })
}

fn split_oci_registry(image: &str) -> Option<(&str, &str)> {
    let (host, rest) = image.split_once('/')?;
    if rest.is_empty() || rest.starts_with('/') || host.ends_with(':') {
        return None;
    }
    if host == "localhost" || host.contains('.') || host.contains(':') {
        Some((host, rest))
    } else {
        None
    }
}

fn ensure_exec_capture_published(meta: &Value) -> Result<(), HostError> {
    let payload = meta.get("metadata").unwrap_or(meta);
    let status = payload
        .get("return")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| {
            HostError::new(
                "incus_exec_no_exit_status",
                "Incus did not report an exit status; the command may still be running",
            )
        })?;
    match status {
        0 => Ok(()),
        CAPTURE_FAILURE => Err(HostError::new(
            "incus_exec_capture_failed",
            format!("Incus exec wrapper failed to publish the result (exit {CAPTURE_FAILURE})"),
        )),
        _ => Err(HostError::new(
            "incus_exec_wrapper_failed",
            format!("Incus exec wrapper exited unexpectedly (exit {status})"),
        )),
    }
}

pub(crate) async fn get_json<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    path: &str,
) -> Result<Value, HostError> {
    send_incus_json(host, config, "GET", path, None).await
}

pub(crate) async fn get_json_optional<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    path: &str,
) -> Result<Option<Value>, HostError> {
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "GET",
            path,
            headers: BTreeMap::new(),
            body: None,
        },
    )
    .await?;
    if resp.status == 404 {
        return Ok(None);
    }
    ensure_ok(path, &resp)?;
    let env = parse_envelope(&resp.body)?;
    Ok(Some(finish_envelope(host, config, env).await?))
}

async fn send_incus_json<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, HostError> {
    let env = send_incus_envelope(host, config, method, path, body).await?;
    finish_envelope(host, config, env).await
}

async fn send_incus_envelope<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<IncusEnvelope, HostError> {
    let mut headers = BTreeMap::new();
    let serialized = body
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| HostError::new("serialize", err.to_string()))?;
    if serialized.is_some() {
        headers.insert("content-type".to_owned(), "application/json".to_owned());
    }
    let resp = send_raw(
        host,
        config,
        RawReq {
            method,
            path,
            headers,
            body: serialized,
        },
    )
    .await?;
    ensure_ok(path, &resp)?;
    parse_envelope(&resp.body)
}

async fn confirm_instance_operation<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    env: IncusEnvelope,
    action: &str,
) -> Result<(), HostError> {
    let sync = env.kind == "sync";
    let asynchronous = env.kind == "async";
    let meta = finish_envelope(host, config, env).await?;
    if sync || (asynchronous && meta.get("status_code").and_then(Value::as_u64) == Some(200)) {
        Ok(())
    } else {
        Err(HostError::new(
            ERR_OPERATION_UNCONFIRMED,
            format!("Incus did not confirm instance {action}"),
        ))
    }
}

async fn finish_envelope<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    env: IncusEnvelope,
) -> Result<Value, HostError> {
    if env.kind == "error" {
        return Err(HostError::new("incus_api", env.error));
    }
    if env.kind != "async" {
        return Ok(env.metadata);
    }
    let op_path = resolve_operation_path(&env)?;
    let wait_path = with_query(
        &format!("{op_path}/wait"),
        &[
            ("timeout", &DEFAULT_OPERATION_TIMEOUT_SECS.to_string()),
            ("project", config.project.as_str()),
        ],
    );
    let resp = send_raw(
        host,
        config,
        RawReq {
            method: "GET",
            path: &wait_path,
            headers: BTreeMap::new(),
            body: None,
        },
    )
    .await?;
    ensure_ok(&wait_path, &resp)?;
    let waited = parse_envelope(&resp.body)?;
    if waited.kind == "error" {
        return Err(HostError::new("incus_operation", waited.error));
    }
    let op: OperationMeta = serde_json::from_value(waited.metadata.clone())
        .unwrap_or(OperationMeta {
            id: String::new(),
            err: String::new(),
        });
    if !op.err.is_empty() {
        return Err(HostError::new("incus_operation", op.err));
    }
    Ok(waited.metadata)
}

fn resolve_operation_path(env: &IncusEnvelope) -> Result<String, HostError> {
    if !env.operation.trim().is_empty() {
        return Ok(env.operation.trim().to_owned());
    }
    let op: OperationMeta = serde_json::from_value(env.metadata.clone())
        .map_err(|err| HostError::new("incus_decode", err.to_string()))?;
    if op.id.trim().is_empty() {
        return Err(HostError::new(
            "incus_operation",
            "async response missing operation path and metadata.id",
        ));
    }
    Ok(format!("/1.0/operations/{}", op.id.trim()))
}

struct RawReq<'a> {
    method: &'a str,
    path: &'a str,
    headers: BTreeMap<String, String>,
    body: Option<String>,
}

async fn send_raw<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    raw: RawReq<'_>,
) -> Result<HttpResponse, HostError> {
    let endpoint = config.endpoint.trim();
    if endpoint.is_empty() {
        return Err(HostError::new(
            "incus_unconfigured",
            "Configure an Incus endpoint before using the incus runtime",
        ));
    }
    let url = format!("{}{}", endpoint.trim_end_matches('/'), raw.path);
    let mut headers = raw.headers;
    let token = config.auth_token.trim();
    if !token.is_empty() {
        headers.insert("authorization".to_owned(), format!("Bearer {token}"));
    }
    let req = HttpRequest {
        method: raw.method.to_owned(),
        url,
        headers,
        body: raw.body,
    };
    call_json(host, services::HTTP, "request", &req).await
}

fn parse_envelope(body: &str) -> Result<IncusEnvelope, HostError> {
    serde_json::from_str(body).map_err(|err| HostError::new("incus_decode", err.to_string()))
}

pub(crate) fn decode_http_body(resp: &HttpResponse) -> String {
    let is_binary = resp
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.to_ascii_lowercase())
        .is_some_and(|ct| ct.contains("octet-stream") || ct.contains("wasm"));
    if !is_binary {
        return resp.body.clone();
    }
    base64::engine::general_purpose::STANDARD
        .decode(resp.body.trim())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_else(|_| resp.body.clone())
}

fn ensure_ok(path: &str, resp: &HttpResponse) -> Result<(), HostError> {
    if resp.status < 400 {
        return Ok(());
    }
    let detail = resp.body.trim();
    let msg = if detail.is_empty() {
        format!("Incus API {path} returned HTTP {}", resp.status)
    } else {
        format!("Incus API {path} returned HTTP {}: {detail}", resp.status)
    };
    Err(HostError::new("incus_http", msg))
}

fn with_project(path: &str, project: &str) -> String {
    let trimmed = project.trim();
    if trimmed.is_empty() || trimmed == "default" {
        return path.to_owned();
    }
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("{path}{sep}project={}", percent_encode(trimmed))
}

fn with_query(path: &str, params: &[(&str, &str)]) -> String {
    let mut out = path.to_owned();
    let mut has_query = path.contains('?');
    for (key, value) in params {
        if *key == "project" && (value.trim().is_empty() || value.trim() == "default") {
            continue;
        }
        out.push(if has_query { '&' } else { '?' });
        has_query = true;
        out.push_str(key);
        out.push('=');
        out.push_str(&percent_encode(value));
    }
    out
}

pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn fnv1a_hex(input: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in input.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}
