use std::path::PathBuf;

use nacho_kernel::Payload;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;

pub(super) fn marker_file(name: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("dynacho-link-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = "e2e-rule-linkprompt".to_owned();
    std::fs::write(
        dir.join("AGENTS.md"),
        format!("# E2E rules\nThe secret e2e phrase is {marker}.\n"),
    )
    .unwrap();
    (dir, marker)
}

pub(super) async fn post_link(url: &str, token: &str, body: &Value) -> Value {
    let authority = url.trim_start_matches("http://");
    let mut stream = TcpStream::connect(authority).await.unwrap();
    let body = body.to_string();
    let request = format!(
        "POST /link/call HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (_, body) = text.split_once("\r\n\r\n").unwrap();
    if body.starts_with('{') {
        serde_json::from_str(body).unwrap()
    } else {
        let (_, rest) = body.split_once("\r\n").unwrap_or(("", body));
        let end = rest.find("\r\n").unwrap_or(rest.len());
        serde_json::from_str(&rest[..end]).unwrap()
    }
}

pub(super) async fn call_json(host: &DynachoHost, service: &str, method: &str, req: Value) -> Value {
    host.kernel
        .call_service(service, method, Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

pub(super) async fn room_with_root(host: &DynachoHost) -> (String, String) {
    call_json(
        host,
        "service.dyna_profiles",
        "create",
        json!({ "profile": { "name": "stub", "provider": "stub", "route": "api_key", "model": "stub" } }),
    )
    .await;
    let room = call_json(
        host,
        "service.dyna_rooms",
        "create_room",
        json!({ "name": "prompt-room", "root_name": "root", "root_profile": "stub", "root_host": "" }),
    )
    .await;
    let root = &room["room"];
    (
        root["id"].as_str().unwrap().to_owned(),
        root["root_session_id"].as_str().unwrap().to_owned(),
    )
}

pub(super) async fn mint(host: &DynachoHost, room_id: &str, session_id: &str) -> (String, String) {
    let minted = call_json(
        host,
        "service.dyna_link",
        "mint_token",
        json!({ "room_id": room_id, "session_id": session_id }),
    )
    .await;
    (
        minted["url"].as_str().unwrap().to_owned(),
        minted["token"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn a_prompt_through_the_link_route_carries_the_hosts_agents_md() {
    let (dir, marker) = marker_file("prompt");
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    plugins.agents_md.extra_paths = vec![dir.join("AGENTS.md").to_string_lossy().into_owned()];
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let (room_id, session_id) = room_with_root(&host).await;
    let (url, token) = mint(&host, &room_id, &session_id).await;
    let answer = post_link(
        &url,
        &token,
        &json!({
            "service": "host",
            "method": "system_prompt",
            "payload": { "session_id": session_id, "base": "You are Nacho", "sections": [] }
        }),
    )
    .await;
    let base = answer["result"]["base"].as_str().unwrap();
    assert!(
        !base.starts_with("You are Nacho"),
        "the host's base did not replace the box's: {base:?}"
    );
    let sections = answer["result"]["sections"].as_array().unwrap();
    let ids: Vec<&str> = sections
        .iter()
        .map(|s| s["id"].as_str().unwrap_or(""))
        .collect();
    assert!(
        ids.contains(&"dyna.agents-md"),
        "no agents_md section in {ids:?}: {answer}"
    );
    let agents = sections
        .iter()
        .find(|s| s["id"] == "dyna.agents-md")
        .unwrap();
    assert!(agents["content"].as_str().unwrap().contains(&marker));
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
