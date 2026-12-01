use nacho_contracts::ui::{UiActionRes, UiSurface};

use super::*;

async fn act(state: &RoomsState, host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.composer",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": action_id,
        "payload": payload,
    });
    decode(owner_call(state, host, "ui_action", req).await.unwrap()).unwrap()
}

async fn main_view(state: &RoomsState, host: &FakeHost) -> String {
    let req = json!({ "slot": "dyna_rooms_main" });
    let surface: UiSurface =
        decode(owner_call(state, host, "render_ui", req).await.unwrap()).unwrap();
    serde_json::to_string(&surface).unwrap()
}

async fn run(
    state: &RoomsState,
    host: &FakeHost,
    session_id: &str,
    name: &str,
) -> Result<Value, HostError> {
    let req = json!({ "session_id": session_id, "name": name, "args": "" });
    owner_call(state, host, "run_command", req).await
}

async fn paused(state: &RoomsState, host: &FakeHost, room_id: &str) -> bool {
    let room = owner_call(state, host, "get_room", json!({ "room_id": room_id }))
        .await
        .unwrap();
    room["paused"].as_bool().unwrap()
}

async fn feed_texts(host: &FakeHost, room_id: &str) -> Vec<String> {
    let mut texts = Vec::new();
    for entry in store::read_feed(host, room_id, 0, None).await.unwrap() {
        texts.push(entry.post.text);
    }
    texts
}

fn command_calls(host: &FakeHost, method: &str) -> Vec<Value> {
    let calls = host.commands_calls.lock().unwrap();
    let mut found = Vec::new();
    for (called, req) in calls.iter() {
        if called == method {
            found.push(req.clone());
        }
    }
    found
}

async fn composing_room(state: &RoomsState, host: &FakeHost) -> CreateRoomRes {
    let created = setup_room(state, host).await;
    host.set_selection(Some(created.room.id.as_str()), None);
    crate::commands::register(host).await;
    created
}

#[tokio::test]
async fn mount_registers_pause_and_unmount_removes_it() {
    let host = FakeHost::default();
    crate::commands::register(&host).await;
    let registered = command_calls(&host, "register_command");
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0]["plugin_id"], "dyna.rooms");
    assert_eq!(registered[0]["service"], "service.dyna_rooms");
    assert_eq!(registered[0]["def"]["name"], "pause");
    assert!(
        !registered[0]["def"]["description"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    crate::commands::unregister(&host).await;
    assert_eq!(
        command_calls(&host, "unregister_plugin"),
        vec![json!({ "plugin_id": "dyna.rooms" })]
    );
}

#[tokio::test]
async fn run_command_pauses_the_sessions_room_and_announces_it_without_a_banner() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let root = created.root_session.id.as_str();
    let room_id = created.room.id.as_str();
    let outcome = run(&state, &host, root, "pause").await.unwrap();
    assert_eq!(outcome, json!({}));
    assert!(paused(&state, &host, room_id).await);
    let events = host.events.lock().unwrap().clone();
    let (topic, data) = events.last().unwrap();
    assert_eq!(topic, "dyna.room.paused");
    assert_eq!(*data, json!({ "room_id": room_id, "paused": true }));
    let err = run(&state, &host, root, "resume").await.unwrap_err();
    assert_eq!(err.code, "unknown_command");
}

#[tokio::test]
async fn a_session_in_no_room_gets_an_error() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    setup_room(&state, &host).await;
    let err = run(&state, &host, "ses_ghost", "pause").await.unwrap_err();
    assert_eq!(err.code, "no_room");
}

#[tokio::test]
async fn a_command_typed_in_the_composer_runs_and_posts_nothing_but_its_banner() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = composing_room(&state, &host).await;
    host.commands_call("register_command", json!({ "def": { "name": "swarm" } }));
    let room_id = created.room.id.as_str();
    let before = feed_texts(&host, room_id).await;
    let res = act(
        &state,
        &host,
        "rooms.post_text",
        json!({ "text": "/swarm go" }),
    )
    .await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(feed_texts(&host, room_id).await, before);
    let runs = command_calls(&host, "run");
    assert_eq!(
        runs,
        vec![json!({ "session_id": created.root_session.id, "name": "swarm", "args": "go" })]
    );
    let view = main_view(&state, &host).await;
    assert!(view.contains("\"ran /swarm\""));
    assert!(view.contains("rooms.dismiss_banner"));
    let res = act(&state, &host, "rooms.dismiss_banner", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert!(!main_view(&state, &host).await.contains("ran /swarm"));
}

#[tokio::test]
async fn paths_and_unknown_commands_post_as_text() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = composing_room(&state, &host).await;
    let room_id = created.room.id.as_str();
    for text in ["/etc/hosts", "/unknown text"] {
        let res = act(&state, &host, "rooms.post_text", json!({ "text": text })).await;
        assert!(res.ok, "{:?}", res.message);
        assert_eq!(feed_texts(&host, room_id).await.last().unwrap(), text);
    }
    let runs = command_calls(&host, "run");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["name"], "unknown");
    assert_eq!(runs[0]["args"], "text");
    assert!(
        !main_view(&state, &host)
            .await
            .contains("rooms.dismiss_banner")
    );
}
