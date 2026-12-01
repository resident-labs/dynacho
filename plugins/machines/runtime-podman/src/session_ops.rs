use std::path::{Component, Path};

use nacho_contracts::agent::{ClearReq, ClearRes};
use nacho_contracts::projects::LocalFsWriteReq;
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::Value;

use crate::api::load_box;
use crate::client;
use crate::host::{Host, HostError, encode};
use crate::manifest::WORKSPACE_PATH;

#[derive(Debug, Deserialize)]
pub(crate) struct BoxWriteFileReq {
    pub session_id: String,
    pub path: String,
    pub content: String,
}

pub(crate) async fn clear<H: Host>(host: &H, request: ClearReq) -> Result<Value, HostError> {
    let Some(record) = load_box(host, &request.session_id).await? else {
        return encode(&ClearRes {
            session_id: request.session_id,
            cleared: false,
        });
    };
    let action = format!("service/{}/clear", services::LOOP);
    let url = client::box_endpoint(record.local_port, &request.session_id, &action);
    let res: ClearRes = client::post_json(host, &record.token, &url, &request).await?;
    encode(&res)
}

pub(crate) async fn write_file<H: Host>(
    host: &H,
    request: BoxWriteFileReq,
) -> Result<Value, HostError> {
    let (root, rel_path) = split_box_path(&request.path)?;
    let Some(record) = load_box(host, &request.session_id).await? else {
        return Err(HostError::new(
            "not_found",
            format!("no box found for session {}", request.session_id),
        ));
    };
    let action = format!("service/{}/write", services::FS_LOCAL);
    let url = client::box_endpoint(record.local_port, &request.session_id, &action);
    let write_req = LocalFsWriteReq {
        root,
        path: rel_path,
        content: request.content,
    };
    client::post_json(host, &record.token, &url, &write_req).await
}

fn split_box_path(raw: &str) -> Result<(String, String), HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HostError::new("invalid_path", "path must not be empty"));
    }
    if Path::new(trimmed)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(HostError::new(
            "invalid_path",
            "path must not contain '..' segments",
        ));
    }
    if let Some(stripped) = trimmed.strip_prefix('/') {
        let rel = stripped.trim_start_matches('/');
        if rel.is_empty() {
            return Err(HostError::new("invalid_path", "path must not be root"));
        }
        return Ok(("/".to_owned(), rel.to_owned()));
    }
    Ok((WORKSPACE_PATH.to_owned(), trimmed.to_owned()))
}
