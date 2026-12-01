use super::*;

use nacho_contracts::ui::{UiActionRes, UiSurface};

async fn act(host: &FakeHost) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.session-composer",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": "rooms.stop_turn",
        "payload": Value::Null,
    });
    decode(owner_call(host, "ui_action", req).await.unwrap()).unwrap()
}

async fn page(host: &FakeHost) -> String {
    let value = owner_call(
        host,
        "render_ui",
        json!({ "slot": "dyna_rooms_session" }),
    )
    .await
    .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    serde_json::to_string(&surface).unwrap()
}

async fn selected_lead(host: &FakeHost) -> String {
    let created = setup_room(host).await;
    let room_id = &created.room.id;
    let lead = start_child(host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    lead.session.id
}

#[tokio::test]
async fn a_running_turn_shows_the_stop_button_and_an_idle_one_does_not() {
    let host = FakeHost::default();
    selected_lead(&host).await;
    assert!(!page(&host).await.contains("rooms.stop_turn"));
    *host.loop_running.lock().unwrap() = true;
    let rendered = page(&host).await;
    assert!(rendered.contains("rooms.stop_turn"));
    assert!(rendered.contains("circle_stop"));
    assert!(rendered.contains("rooms.post_dm"));
    assert!(rendered.contains("Thinking..."));
    assert!(rendered.contains("circle cx"));
    assert!(!rendered.contains("\"type\":\"spinner\""));
}

#[tokio::test]
async fn stop_turn_cancels_the_selected_session_on_the_runtime_service() {
    let host = FakeHost::default();
    let session_id = selected_lead(&host).await;
    *host.runtimes_cancel.lock().unwrap() = true;
    let res = act(&host).await;
    assert!(res.ok, "{:?}", res.message);
    let cancels = host.cancels.lock().unwrap();
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].0, services::RUNTIMES);
    assert_eq!(cancels[0].1["session_id"], session_id.as_str());
}

#[tokio::test]
async fn stop_turn_falls_back_to_the_loop_without_the_runtime_service() {
    let host = FakeHost::default();
    let session_id = selected_lead(&host).await;
    let res = act(&host).await;
    assert!(res.ok, "{:?}", res.message);
    let cancels = host.cancels.lock().unwrap();
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].0, services::LOOP);
    assert_eq!(cancels[0].1["session_id"], session_id.as_str());
}

#[tokio::test]
async fn stop_turn_without_a_selected_session_fails() {
    let host = FakeHost::default();
    setup_room(&host).await;
    let res = act(&host).await;
    assert!(!res.ok);
    assert!(host.cancels.lock().unwrap().is_empty());
}
