use super::*;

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
