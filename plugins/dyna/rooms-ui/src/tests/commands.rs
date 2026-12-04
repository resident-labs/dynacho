use std::sync::Arc;

use nacho_contracts::ui::{UiActionRes, UiSurface};

use super::*;

type Runs = Arc<Mutex<Vec<Value>>>;

fn commands_host(runs: &Runs) -> FakeHost {
    let runs = Arc::clone(runs);
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if (service, method) != (services::COMMANDS, "run") {
                return None;
            }
            runs.lock().unwrap().push(input.clone());
            let name = input["name"].as_str().unwrap_or_default();
            let found = name == "swarm";
            Some(Ok(
                json!({ "found": found, "banner": format!("ran /{name}") }),
            ))
        })),
        ..FakeHost::default()
    }
}

async fn act(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.composer",
        "plugin_id": ID,
        "service": SERVICE,
        "action_id": action_id,
        "payload": payload,
    });
    decode(owner_call(host, "ui_action", req).await.unwrap()).unwrap()
}

async fn main_view(host: &FakeHost) -> String {
    let req = json!({ "slot": "dyna_rooms_main" });
    let surface: UiSurface = decode(owner_call(host, "render_ui", req).await.unwrap()).unwrap();
    serde_json::to_string(&surface).unwrap()
}

async fn feed_texts(host: &FakeHost, room_id: &str) -> Vec<String> {
    let mut texts = Vec::new();
    for entry in rooms::read_feed(host, room_id, 0, None).await.unwrap() {
        texts.push(entry.post.text);
    }
    texts
}

async fn composing_room(host: &FakeHost) -> CreateRoomRes {
    let created = setup_room(host).await;
    host.set_selection(Some(created.room.id.as_str()), None);
    created
}

#[tokio::test]
async fn a_command_typed_in_the_composer_runs_and_posts_nothing_but_its_banner() {
    let runs = Runs::default();
    let host = commands_host(&runs);
    let created = composing_room(&host).await;
    let room_id = created.room.id.as_str();
    let before = feed_texts(&host, room_id).await;
    let res = act(&host, "rooms.post_text", json!({ "text": "/swarm go" })).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(feed_texts(&host, room_id).await, before);
    assert_eq!(
        *runs.lock().unwrap(),
        vec![json!({ "session_id": created.root_session.id, "name": "swarm", "args": "go" })]
    );
    let key = (
        "dyna_rooms_ui_state".to_owned(),
        "ui_room_banner".to_owned(),
    );
    assert!(host.kv.lock().unwrap().contains_key(&key));
    let view = main_view(&host).await;
    assert!(view.contains("\"ran /swarm\""));
    assert!(view.contains("rooms.dismiss_banner"));
    let res = act(&host, "rooms.dismiss_banner", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    assert!(!main_view(&host).await.contains("ran /swarm"));
}

#[tokio::test]
async fn paths_and_unknown_commands_post_as_text() {
    let runs = Runs::default();
    let host = commands_host(&runs);
    let created = composing_room(&host).await;
    let room_id = created.room.id.as_str();
    for text in ["/etc/hosts", "/unknown text"] {
        let res = act(&host, "rooms.post_text", json!({ "text": text })).await;
        assert!(res.ok, "{:?}", res.message);
        assert_eq!(feed_texts(&host, room_id).await.last().unwrap(), text);
    }
    let runs = runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["name"], "unknown");
    assert_eq!(runs[0]["args"], "text");
    assert!(!main_view(&host).await.contains("rooms.dismiss_banner"));
}

fn clear_routing_host(
    runs: &Runs,
    clears: &Runs,
    clear_result: Arc<Mutex<Result<Value, HostError>>>,
) -> FakeHost {
    let runs = Arc::clone(runs);
    let clears = Arc::clone(clears);
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if (service, method) == (ROOMS_SERVICE, "clear_context") {
                clears.lock().unwrap().push(input.clone());
                return Some(clear_result.lock().unwrap().clone());
            }
            if (service, method) != (services::COMMANDS, "run") {
                return None;
            }
            runs.lock().unwrap().push(input.clone());
            let name = input["name"].as_str().unwrap_or_default();
            let found = name == "swarm";
            Some(Ok(
                json!({ "found": found, "banner": format!("ran /{name}") }),
            ))
        })),
        ..FakeHost::default()
    }
}

#[tokio::test]
async fn clear_routes_case_insensitively_to_rooms_clear_context_with_banner_and_error() {
    let runs = Runs::default();
    let clears = Runs::default();
    let reply = Arc::new(Mutex::new(Ok(
        json!({ "found": true, "banner": "Context cleared." }),
    )));
    let host = clear_routing_host(&runs, &clears, Arc::clone(&reply));
    let created = composing_room(&host).await;
    let room_id = created.room.id.as_str();
    let before = feed_texts(&host, room_id).await;

    let res = act(&host, "rooms.post_text", json!({ "text": "/CLEAR" })).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(feed_texts(&host, room_id).await, before);
    assert!(runs.lock().unwrap().is_empty());
    assert_eq!(
        *clears.lock().unwrap(),
        vec![json!({ "session_id": created.root_session.id })]
    );
    let view = main_view(&host).await;
    assert!(view.contains("\"Context cleared.\""));
    assert!(view.contains("\"info\""));
    assert!(view.contains("rooms.dismiss_banner"));

    *reply.lock().unwrap() = Ok(json!({ "found": true, "error": "session is busy" }));
    let res = act(&host, "rooms.post_text", json!({ "text": "/clear" })).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(feed_texts(&host, room_id).await, before);
    assert!(runs.lock().unwrap().is_empty());
    assert_eq!(clears.lock().unwrap().len(), 2);
    let view = main_view(&host).await;
    assert!(view.contains("\"session is busy\""));
    assert!(view.contains("\"circle-alert\""));

    let res = act(&host, "rooms.post_text", json!({ "text": "/swarm go" })).await;
    assert!(res.ok, "{:?}", res.message);
    assert_eq!(clears.lock().unwrap().len(), 2);
    assert_eq!(
        *runs.lock().unwrap(),
        vec![json!({ "session_id": created.root_session.id, "name": "swarm", "args": "go" })]
    );
}

#[tokio::test]
async fn clear_transport_error_fails_without_posting_to_feed() {
    let runs = Runs::default();
    let clears = Runs::default();
    let reply = Arc::new(Mutex::new(Err(HostError::new(
        "unavailable",
        "rooms unavailable",
    ))));
    let host = clear_routing_host(&runs, &clears, reply);
    let created = composing_room(&host).await;
    let room_id = created.room.id.as_str();
    let before = feed_texts(&host, room_id).await;

    let res = act(&host, "rooms.post_text", json!({ "text": "/clear" })).await;
    assert!(!res.ok);
    assert!(
        res.message
            .as_deref()
            .unwrap_or_default()
            .contains("rooms unavailable")
    );
    assert_eq!(feed_texts(&host, room_id).await, before);
    assert!(runs.lock().unwrap().is_empty());
    assert_eq!(
        *clears.lock().unwrap(),
        vec![json!({ "session_id": created.root_session.id })]
    );
}
