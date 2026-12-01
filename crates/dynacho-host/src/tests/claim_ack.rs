use serde_json::{Value, json};

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;

use super::link_prompt::{call_json, mint, post_link};

async fn box_room(host: &DynachoHost) -> (String, String) {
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
        json!({ "name": "claim-room", "root_name": "root", "root_profile": "stub", "root_host": "box-1" }),
    )
    .await;
    let root = &room["room"];
    (
        root["id"].as_str().unwrap().to_owned(),
        root["root_session_id"].as_str().unwrap().to_owned(),
    )
}

async fn steer_in_an_active_turn(host: &DynachoHost, room_id: &str, session_id: &str) {
    call_json(
        host,
        "service.dyna_rooms",
        "owner_set_paused",
        json!({ "room_id": room_id, "paused": true }),
    )
    .await;
    call_json(
        host,
        "service.dyna_rooms",
        "owner_post",
        json!({ "room_id": room_id, "text": "change direction" }),
    )
    .await;
    let key = json!({ "namespace": "dyna_rooms_sess", "key": format!("sess:{session_id}") });
    let found = call_json(host, "service.storage", "kv_get", key.clone()).await;
    let mut runtime = found["value"].clone();
    runtime["active_turn"] = json!({ "turn_id": "turn_1", "started_at_ms": 1 });
    let put = json!({ "namespace": key["namespace"], "key": key["key"], "value": runtime });
    call_json(host, "service.storage", "kv_put", put).await;
    call_json(
        host,
        "service.dyna_rooms",
        "owner_set_paused",
        json!({ "room_id": room_id, "paused": false }),
    )
    .await;
}

async fn step(url: &str, token: &str, at: (u64, u32), applied: Value) -> Vec<String> {
    let answer = post_link(
        url,
        token,
        &json!({
            "service": "host",
            "method": "pre_model",
            "payload": { "session_id": "box-side-id", "turn_id": at.0, "step": at.1, "messages": [] },
            "applied": applied
        }),
    )
    .await;
    answer["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["visible"] == json!(true))
        .map(|message| message["content"].as_str().unwrap_or("").to_owned())
        .collect()
}

#[tokio::test]
async fn a_steer_is_sent_again_until_the_box_names_its_step_as_applied() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    plugins.rooms.remote_runtime = Some("box".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let (room_id, session_id) = box_room(&host).await;
    let (url, token) = mint(&host, &room_id, &session_id).await;
    steer_in_an_active_turn(&host, &room_id, &session_id).await;

    let first = step(&url, &token, (1, 1), Value::Null).await;
    let lost = step(&url, &token, (1, 2), json!({ "turn_id": 1, "step": 0 })).await;
    let applied = step(&url, &token, (1, 3), json!({ "turn_id": 1, "step": 2 })).await;

    assert!(first.iter().any(|m| m.contains("change direction")), "{first:?}");
    assert!(lost.iter().any(|m| m.contains("change direction")), "{lost:?}");
    assert!(applied.is_empty(), "{applied:?}");
    host.shutdown().await;
}
