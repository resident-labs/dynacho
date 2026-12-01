use std::collections::BTreeMap;

use nacho_contracts::agent::TurnRes;
use nacho_contracts::http::{HttpRequest, HttpResponse, HttpStreamReq};
use nacho_contracts::projects::{
    AddProjectReq, GitDiffReq, GitDiffRes, GitStatusReq, GitStatusRes, ProjectInfo,
    ProjectSessionReq, ShellRunReq, ShellRunRes,
};
use nacho_contracts::services;
use nacho_contracts::session::{AppendEventReq, GetEventsReq, GetEventsRes};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::customizer::BoxPluginSpec;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::WORKSPACE_PATH;

const READY_MAX_ATTEMPTS: usize = 20;

pub(crate) async fn wait_ready<H: Host>(
    host: &H,
    local_port: u16,
    token: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let url = box_endpoint(local_port, session_id, "status");
    let http_req = HttpRequest {
        method: "GET".to_owned(),
        url: url.clone(),
        headers: auth_headers(token),
        body: None,
    };
    let sleep_req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command: "sleep 0.5".to_owned(),
        timeout_ms: Some(2_000),
        session_id: None,
        stdin: None,
    };
    for attempt in 0..READY_MAX_ATTEMPTS {
        if let Ok(resp) =
            call_json::<_, _, HttpResponse>(host, services::HTTP, "request", &http_req).await
            && resp.status == 200
        {
            return Ok(());
        }
        if attempt + 1 < READY_MAX_ATTEMPTS {
            let _ =
                call_json::<_, _, ShellRunRes>(host, services::SHELL_LOCAL, "run", &sleep_req)
                    .await;
        }
    }
    Err(HostError::new(
        "podman_not_ready",
        format!("container HTTP endpoint {url} did not become ready"),
    ))
}

pub(crate) fn box_endpoint(local_port: u16, session_id: &str, action: &str) -> String {
    format!("http://127.0.0.1:{local_port}/sessions/{session_id}/{action}")
}

pub(crate) fn auth_headers(token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if !token.trim().is_empty() {
        headers.insert("authorization".to_owned(), format!("Bearer {token}"));
    }
    headers
}

pub(crate) async fn post_stream<H, Req>(
    host: &H,
    local_port: u16,
    token: &str,
    session_id: &str,
    request: &Req,
) -> Result<TurnRes, HostError>
where
    H: Host,
    Req: Serialize,
{
    let stream_url = box_endpoint(local_port, session_id, "turn/stream");
    let fallback_url = box_endpoint(local_port, session_id, "turn");
    let body = serde_json::to_string(request)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    let mut headers = auth_headers(token);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let stream_req = HttpStreamReq {
        method: "POST".to_owned(),
        url: stream_url.clone(),
        headers,
        body: Some(body),
        session_id: session_id.to_owned(),
        protocol: "nacho-turn".to_owned(),
        delta_extractor: None,
    };
    match call_json::<_, _, HttpResponse>(host, services::HTTP, "request_stream", &stream_req).await
    {
        Ok(resp) if resp.status < 400 => parse_stream_turn(&resp.body),
        Ok(resp) if resp.status == 404 => post_json(host, token, &fallback_url, request).await,
        Ok(resp) => Err(http_status_error(&stream_url, resp.status, &resp.body)),
        Err(err) if err.code == "unknown_method" || err.code == "unknown" => {
            post_json(host, token, &fallback_url, request).await
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn post_response<H, Req>(
    host: &H,
    token: &str,
    url: &str,
    request: &Req,
) -> Result<HttpResponse, HostError>
where
    H: Host,
    Req: Serialize,
{
    let body = serde_json::to_string(request)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    let mut headers = auth_headers(token);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let http_req = HttpRequest {
        method: "POST".to_owned(),
        url: url.to_owned(),
        headers,
        body: Some(body),
    };
    call_json(host, services::HTTP, "request", &http_req).await
}

pub(crate) async fn post_json<H, Req, Res>(
    host: &H,
    token: &str,
    url: &str,
    request: &Req,
) -> Result<Res, HostError>
where
    H: Host,
    Req: Serialize,
    Res: DeserializeOwned,
{
    let response = post_response(host, token, url, request).await?;
    if response.status >= 400 {
        return Err(http_status_error(url, response.status, &response.body));
    }
    serde_json::from_str(&response.body)
        .map_err(|error| HostError::new("podman_decode", error.to_string()))
}

pub(crate) async fn bind_workspace<H: Host>(
    host: &H,
    local_port: u16,
    token: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let mkdir_url = box_endpoint(local_port, session_id, "service/service.shell_local/run");
    let mkdir_req = ShellRunReq {
        cwd: "/".to_owned(),
        command: format!("mkdir -p {WORKSPACE_PATH}"),
        timeout_ms: Some(10_000),
        session_id: None,
        stdin: None,
    };
    let made: ShellRunRes = post_json(host, token, &mkdir_url, &mkdir_req).await?;
    if made.exit_code != 0 {
        return Err(HostError::new("workspace_mkdir_failed", made.stderr));
    }
    let add_url = box_endpoint(local_port, session_id, "service/service.projects/add");
    let add_req = AddProjectReq {
        path: WORKSPACE_PATH.to_owned(),
        name: Some("workspace".to_owned()),
    };
    let project: ProjectInfo = post_json(host, token, &add_url, &add_req).await?;
    let bind_url = box_endpoint(
        local_port,
        session_id,
        "service/service.projects/bind_session",
    );
    let bind_req = ProjectSessionReq {
        session_id: session_id.to_owned(),
        project_id: project.id,
    };
    let _: Value = post_json(host, token, &bind_url, &bind_req).await?;
    Ok(())
}

pub(crate) async fn sync_remote_events<H: Host>(
    host: &H,
    local_port: u16,
    token: &str,
    session_id: &str,
) {
    let url = box_endpoint(local_port, session_id, "events");
    let local_req = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq: 0,
        limit: None,
    };
    let existing =
        call_json::<_, _, GetEventsRes>(host, services::SESSION, "get_events", &local_req)
            .await
            .map_or(0, |res| res.events.len());
    let http_req = HttpRequest {
        method: "GET".to_owned(),
        url,
        headers: auth_headers(token),
        body: None,
    };
    let Ok(resp) = call_json::<_, _, HttpResponse>(host, services::HTTP, "request", &http_req).await
    else {
        return;
    };
    if resp.status >= 400 {
        return;
    }
    let Ok(remote) = serde_json::from_str::<GetEventsRes>(&resp.body) else {
        return;
    };
    for event in remote.events.into_iter().skip(existing) {
        let append = AppendEventReq {
            session_id: session_id.to_owned(),
            kind: event.kind,
            payload: event.payload,
        };
        let _ = call_void(host, services::SESSION, "append_event", &append).await;
    }
}

pub(crate) async fn remote_git_status<H: Host>(
    host: &H,
    local_port: u16,
    token: &str,
    session_id: &str,
) -> GitStatusRes {
    let url = box_endpoint(local_port, session_id, "service/service.git_local/status");
    let req = GitStatusReq {
        root: WORKSPACE_PATH.to_owned(),
    };
    post_json(host, token, &url, &req).await.unwrap_or_default()
}

pub(crate) async fn remote_git_diff<H: Host>(
    host: &H,
    local_port: u16,
    token: &str,
    session_id: &str,
    path: Option<String>,
) -> GitDiffRes {
    let url = box_endpoint(local_port, session_id, "service/service.git_local/diff");
    let req = GitDiffReq {
        root: WORKSPACE_PATH.to_owned(),
        path,
    };
    post_json(host, token, &url, &req).await.unwrap_or_default()
}

pub(crate) async fn apply_box_plugins<H: Host>(
    host: &H,
    local_port: u16,
    box_token: &str,
    session_id: &str,
    plugins: &[BoxPluginSpec],
) -> Result<(), HostError> {
    for plugin in plugins {
        if plugin.wasm_path.trim().is_empty() {
            continue;
        }
        let load_url = box_endpoint(
            local_port,
            session_id,
            "service/service.kernel_control/load_plugin_file",
        );
        let _: Value = post_json(
            host,
            box_token,
            &load_url,
            &serde_json::json!({ "path": plugin.wasm_path }),
        )
        .await?;
        if let (Some(service), Some(method)) = (
            plugin.configure_service.as_deref(),
            plugin.configure_method.as_deref(),
        ) {
            let cfg_url = box_endpoint(
                local_port,
                session_id,
                &format!("service/{service}/{method}"),
            );
            let _: Value =
                post_json(host, box_token, &cfg_url, &plugin.configure_payload).await?;
        }
    }
    Ok(())
}

pub(crate) fn http_status_error(url: &str, status: u16, body: &str) -> HostError {
    let snippet: String = body.trim().chars().take(240).collect();
    let msg = if snippet.is_empty() {
        format!("POST {url} returned status {status}")
    } else {
        format!("POST {url} returned status {status}: {snippet}")
    };
    HostError::new("podman_http", msg)
}

fn parse_stream_turn(body: &str) -> Result<TurnRes, HostError> {
    for line in body.lines() {
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("done") => {
                let turn = value.get("turn").cloned().unwrap_or(Value::Null);
                return serde_json::from_value(turn)
                    .map_err(|error| HostError::new("podman_decode", error.to_string()));
            }
            Some("error") => {
                let msg = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Podman turn failed");
                return Err(HostError::new("podman_turn", msg));
            }
            _ => {}
        }
    }
    serde_json::from_str(body).map_err(|error| HostError::new("podman_decode", error.to_string()))
}
