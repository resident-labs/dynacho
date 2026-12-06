use std::sync::Arc;

use dyna_rooms_ui::DynaRoomsUiNativePlugin;
use nacho_contracts::services;
use nacho_kernel::Payload;
use serde_json::{Value, json};

use crate::{DynachoHost, PluginsConfig};

fn find<'a>(node: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
    if node[key] == value {
        return Some(node);
    }
    match node {
        Value::Array(items) => items.iter().find_map(|item| find(item, key, value)),
        Value::Object(fields) => fields.values().find_map(|item| find(item, key, value)),
        _ => None,
    }
}

async fn call_json(host: &DynachoHost, service: &str, method: &str, input: Value) -> Value {
    let out = host
        .kernel
        .call_service(service, method, Payload::json(&input).unwrap())
        .await
        .unwrap();
    if out.body.is_empty() {
        Value::Null
    } else {
        out.parse_json().unwrap()
    }
}

async fn set_selection(host: &DynachoHost, room_id: &str, session_id: &str) {
    let _ = call_json(
        host,
        services::STORAGE,
        "kv_put",
        json!({
            "namespace": "dyna_ui_state",
            "key": "selection",
            "value": { "active_room_id": room_id, "active_session_id": session_id }
        }),
    )
    .await;
}

async fn create_room(host: &DynachoHost, name: &str) -> (String, String) {
    let res = call_json(
        host,
        "service.dyna_rooms",
        "create_room",
        json!({ "name": name, "root_name": "root", "root_profile": "neon" }),
    )
    .await;
    (
        res["room"]["id"].as_str().unwrap().to_owned(),
        res["root_session"]["id"].as_str().unwrap().to_owned(),
    )
}

async fn submit_owner_op(host: &DynachoHost, room_id: &str, session_id: &str, title: &str) -> String {
    let res = call_json(
        host,
        "service.dyna_ops",
        "op_submit",
        json!({
            "plugin_id": "dyna.rooms",
            "kind": "session.start",
            "room_id": room_id,
            "actor": { "kind": "session", "session": session_id },
            "summary": title,
            "class": "owner",
            "execute_service": "service.dyna_rooms"
        }),
    )
    .await;
    res["operation"]["id"].as_str().unwrap().to_owned()
}

async fn render_session_page(host: &DynachoHost) -> Value {
    call_json(
        host,
        "service.dyna_rooms_ui",
        "render_ui",
        json!({ "slot": "dyna_rooms_session" }),
    )
    .await
}

async fn setup_neon_profile(host: &DynachoHost) {
    let _ = call_json(
        host,
        "service.dyna_profiles",
        "create",
        json!({
            "profile": {
                "name": "neon",
                "provider": "antigravity",
                "model": "gemini-2.5-pro"
            }
        }),
    )
    .await;
}

async fn open_details_panel(host: &DynachoHost) {
    let _ = call_json(
        host,
        "service.dyna_rooms_ui",
        "ui_action",
        json!({
            "surface_id": "dyna.rooms.session-view",
            "plugin_id": "dyna.rooms-ui",
            "service": "service.dyna_rooms_ui",
            "action_id": "rooms.toggle_panel",
            "payload": null
        }),
    )
    .await;
}

#[tokio::test]
async fn mounted_details_panel_scopes_ops_cards_to_selected_room_without_selection_events() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let _ = host
        .kernel
        .register_plugin(Arc::new(DynaRoomsUiNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    setup_neon_profile(&host).await;

    let (room_a, root_a) = create_room(&host, "room-a").await;
    let (room_b, root_b) = create_room(&host, "room-b").await;
    let op_a = submit_owner_op(&host, &room_a, &root_a, "op-in-room-a").await;
    let op_b = submit_owner_op(&host, &room_b, &root_b, "op-in-room-b").await;
    open_details_panel(&host).await;

    set_selection(&host, &room_a, &root_a).await;
    let page_a = render_session_page(&host).await;
    assert!(page_a.to_string().contains("op-in-room-a"));
    assert!(!page_a.to_string().contains("op-in-room-b"));
    assert_eq!(
        find(&page_a, "id", &format!("dyna.ops.approve.{op_a}")).unwrap()["payload"]["id"],
        op_a
    );

    set_selection(&host, &room_b, &root_b).await;
    let page_b = render_session_page(&host).await;
    assert!(page_b.to_string().contains("op-in-room-b"));
    assert!(!page_b.to_string().contains("op-in-room-a"));
    assert_eq!(
        find(&page_b, "id", &format!("dyna.ops.approve.{op_b}")).unwrap()["payload"]["id"],
        op_b
    );
    assert_eq!(
        find(&page_b, "id", &format!("dyna.ops.deny.{op_b}")).unwrap()["payload"]["id"],
        op_b
    );

    host.shutdown().await;
}

#[tokio::test]
async fn mounting_and_reloading_rooms_ui_after_ops_preserves_requests_section() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    setup_neon_profile(&host).await;
    let (room_id, root_id) = create_room(&host, "reload-room").await;
    let op_id = submit_owner_op(&host, &room_id, &root_id, "op-survives-reload").await;

    let _ = host
        .kernel
        .register_plugin(Arc::new(DynaRoomsUiNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    open_details_panel(&host).await;
    set_selection(&host, &room_id, &root_id).await;
    assert!(
        render_session_page(&host)
            .await
            .to_string()
            .contains("op-survives-reload")
    );

    host.kernel.unload("dyna.rooms-ui").await.unwrap();
    let _ = host
        .kernel
        .register_plugin(Arc::new(DynaRoomsUiNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    let after_reload = render_session_page(&host).await;
    assert!(after_reload.to_string().contains("op-survives-reload"));
    assert_eq!(
        find(&after_reload, "id", &format!("dyna.ops.approve.{op_id}")).unwrap()["payload"]["id"],
        op_id
    );

    host.shutdown().await;
}
