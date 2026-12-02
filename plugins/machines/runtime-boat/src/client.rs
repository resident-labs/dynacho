use std::collections::BTreeMap;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::BoatRuntimeConfig;
use crate::host::{Host, HostError, call_json};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoatSandbox {
    pub id: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct BoatCommandRes {
    #[serde(default, alias = "exitCode")]
    pub exit_code: i32,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub(crate) struct BoatFileReadRes {
    #[serde(default)]
    pub content: String,
}

pub(crate) async fn create_sandbox<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
) -> Result<BoatSandbox, HostError> {
    let body = json!({
        "ttlSeconds": config.ttl_secs,
        "type": config.instance_type,
        "environment": config.environment,
    });
    let resp = send_json(host, config, "POST", "/sandboxes", Some(&body)).await?;
    parse_json(&resp.body)
}

pub(crate) async fn get_sandbox<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
) -> Result<Option<BoatSandbox>, HostError> {
    let path = format!("/sandboxes/{sandbox_id}");
    let resp = send_raw(host, config, "GET", &path, None).await?;
    if resp.status == 404 {
        return Ok(None);
    }
    ensure_ok(&path, &resp)?;
    parse_json(&resp.body).map(Some)
}

pub(crate) async fn resume_sandbox<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
) -> Result<(), HostError> {
    let path = format!("/sandboxes/{sandbox_id}/resume");
    let _ = send_json(host, config, "POST", &path, None).await?;
    Ok(())
}

pub(crate) async fn stop_sandbox<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
) -> Result<(), HostError> {
    let path = format!("/sandboxes/{sandbox_id}/stop");
    let _ = send_json(host, config, "POST", &path, None).await?;
    Ok(())
}

pub(crate) async fn delete_sandbox<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
) -> Result<(), HostError> {
    let path = format!("/sandboxes/{sandbox_id}");
    let resp = send_raw(host, config, "DELETE", &path, None).await?;
    if resp.status == 404 {
        return Ok(());
    }
    ensure_ok(&path, &resp)
}

pub(crate) async fn exec_command<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
    command: &str,
) -> Result<BoatCommandRes, HostError> {
    let path = format!("/sandboxes/{sandbox_id}/commands");
    let body = json!({
        "command": command,
        "stream": false,
    });
    let resp = send_json(host, config, "POST", &path, Some(&body)).await?;
    parse_json(&resp.body)
}

pub(crate) async fn read_file<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
    file_path: &str,
) -> Result<String, HostError> {
    let path = format!(
        "/sandboxes/{sandbox_id}/files?path={}",
        percent_encode(file_path)
    );
    let resp = send_json(host, config, "GET", &path, None).await?;
    if let Ok(parsed) = serde_json::from_str::<BoatFileReadRes>(&resp.body)
        && !parsed.content.is_empty()
    {
        return Ok(parsed.content);
    }
    Ok(resp.body)
}

pub(crate) async fn write_file<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
    file_path: &str,
    content: &str,
) -> Result<(), HostError> {
    let path = format!("/sandboxes/{sandbox_id}/files");
    let body = json!({
        "path": file_path,
        "content": content,
    });
    let _ = send_json(host, config, "PUT", &path, Some(&body)).await?;
    Ok(())
}

pub(crate) async fn search_files<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    sandbox_id: &str,
    query: &str,
    search_path: &str,
) -> Result<String, HostError> {
    let path = format!(
        "/sandboxes/{sandbox_id}/files/search?q={}&path={}",
        percent_encode(query),
        percent_encode(search_path),
    );
    let resp = send_json(host, config, "GET", &path, None).await?;
    Ok(resp.body)
}

async fn send_json<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<HttpResponse, HostError> {
    let serialized = body
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| HostError::new("serialize", err.to_string()))?;
    let resp = send_raw(host, config, method, path, serialized).await?;
    ensure_ok(path, &resp)?;
    Ok(resp)
}

async fn send_raw<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
    method: &str,
    path: &str,
    body: Option<String>,
) -> Result<HttpResponse, HostError> {
    let api_key = config.api_key.trim();
    if api_key.is_empty() {
        return Err(HostError::new(
            "boat_unconfigured",
            "Configure a boat.dev API key before using the boat runtime",
        ));
    }
    let url = format!("{}{path}", config.base_url.trim_end_matches('/'));
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {api_key}"));
    if body.is_some() {
        headers.insert("content-type".to_owned(), "application/json".to_owned());
    }
    let req = HttpRequest {
        method: method.to_owned(),
        url,
        headers,
        body,
    };
    call_json(host, services::HTTP, "request", &req).await
}

fn ensure_ok(path: &str, resp: &HttpResponse) -> Result<(), HostError> {
    if resp.status < 400 {
        return Ok(());
    }
    let detail = resp.body.trim();
    let msg = if detail.is_empty() {
        format!("boat API {path} returned HTTP {}", resp.status)
    } else {
        format!("boat API {path} returned HTTP {}: {detail}", resp.status)
    };
    Err(HostError::new("boat_http", msg))
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &str) -> Result<T, HostError> {
    serde_json::from_str(body).map_err(|err| HostError::new("boat_decode", err.to_string()))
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
