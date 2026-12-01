use serde_json::json;

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;

use super::link_prompt::{marker_file, mint, post_link, room_with_root};

#[tokio::test]
async fn a_pre_model_call_through_the_link_route_runs_the_hosts_interceptors() {
    let (dir, marker) = marker_file("pre-model");
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    plugins.agents_md.extra_paths = vec![dir.join("AGENTS.md").to_string_lossy().into_owned()];
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let (room_id, session_id) = room_with_root(&host).await;
    let (url, token) = mint(&host, &room_id, &session_id).await;
    post_link(
        &url,
        &token,
        &json!({
            "service": "host",
            "method": "system_prompt",
            "payload": { "session_id": session_id, "base": "You are Nacho", "sections": [] }
        }),
    )
    .await;
    std::fs::write(
        dir.join("AGENTS.md"),
        format!("# E2E rules\nThe secret e2e phrase is {marker}, changed.\n"),
    )
    .unwrap();

    let answer = post_link(
        &url,
        &token,
        &json!({
            "service": "host",
            "method": "pre_model",
            "payload": { "session_id": "box-side-id", "turn_id": 1, "step": 0, "messages": [] }
        }),
    )
    .await;

    assert_eq!(answer["result"]["session_id"], json!(session_id));
    let contents: Vec<&str> = answer["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].as_str().unwrap_or(""))
        .collect();
    assert!(
        contents
            .iter()
            .any(|content| content.contains("Contacts: you=")),
        "no live context from rooms in {contents:?}: {answer}"
    );
    assert!(
        contents.iter().any(|content| content.contains("changed")),
        "no prompt-diff update in {contents:?}: {answer}"
    );
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
