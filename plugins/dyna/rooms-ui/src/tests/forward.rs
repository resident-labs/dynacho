use nacho_contracts::ui::{UiActionRes, UiSurface};

use super::*;

async fn act(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.composer",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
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

async fn owner_says(host: &FakeHost, room_id: &str, body: Value) -> PostRes {
    let mut req = body;
    req["room_id"] = json!(room_id);
    decode(owner_call(host, "owner_post", req).await.unwrap()).unwrap()
}

async fn post_ref(host: &FakeHost, room_id: &str, text: &str) -> Value {
    let feed = rooms::read_feed(host, room_id, 0, None).await.unwrap();
    let entry = feed.into_iter().find(|e| e.post.text == text).unwrap();
    json!({ "seq": entry.seq, "event_id": entry.id })
}

async fn last_text(host: &FakeHost, room_id: &str) -> String {
    let feed = rooms::read_feed(host, room_id, 0, None).await.unwrap();
    feed.last().unwrap().post.text.clone()
}

fn escape_bindings(host: &FakeHost) -> Value {
    let calls = host.shell_calls.lock().unwrap().clone();
    let mut last = Value::Null;
    for (method, req) in calls {
        if method == "register_keybindings" {
            last = req["bindings"].clone();
        }
    }
    last
}

async fn quoting_room(host: &FakeHost) -> String {
    let created = setup_room(host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(host, &room_id, json!({"text": "worth sharing"})).await;
    let post = post_ref(host, &room_id, "worth sharing").await;
    let chosen = act(host, "rooms.forward_post", post).await;
    assert!(chosen.ok, "{:?}", chosen.message);
    main_view(host).await;
    room_id
}

#[tokio::test]
async fn forward_sits_beside_copy_and_quotes_the_post_in_the_composer() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(&host, &room_id, json!({"text": "worth sharing"})).await;
    let view = main_view(&host).await;
    assert!(view.contains("rooms.forward_post"));
    assert!(view.contains("\"tooltip\":\"Forward\""));
    let post = post_ref(&host, &room_id, "worth sharing").await;

    let chosen = act(&host, "rooms.forward_post", post).await;

    assert!(chosen.ok, "{:?}", chosen.message);
    let quoting = main_view(&host).await;
    assert!(quoting.contains("Forwarding a post from"));
    assert!(quoting.contains("Remove forwarded post"));
    assert_eq!(escape_bindings(&host)[0]["action_id"], "rooms.escape");
}

#[tokio::test]
async fn sending_carries_the_quote_and_clears_it() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(&host, &room_id, json!({"text": "worth sharing"})).await;
    let post = post_ref(&host, &room_id, "worth sharing").await;
    act(&host, "rooms.forward_post", post).await;

    let sent = act(&host, "rooms.post_text", json!({ "text": "" })).await;

    assert!(sent.ok, "{:?}", sent.message);
    assert!(
        last_text(&host, &room_id)
            .await
            .starts_with("> **Forwarded from owner** · ")
    );
    assert!(!main_view(&host).await.contains("Forwarding a post from"));
}

#[tokio::test]
async fn removing_the_quote_clears_it_and_releases_escape() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(&host, &room_id, json!({"text": "worth sharing"})).await;
    let post = post_ref(&host, &room_id, "worth sharing").await;
    act(&host, "rooms.forward_post", post).await;
    main_view(&host).await;
    assert_eq!(escape_bindings(&host)[0]["action_id"], "rooms.escape");

    let removed = act(&host, "rooms.remove_forward", Value::Null).await;

    assert!(removed.ok, "{:?}", removed.message);
    assert!(!main_view(&host).await.contains("Forwarding a post from"));
    assert_eq!(escape_bindings(&host), json!([]));
}

#[tokio::test]
async fn escape_is_bound_only_while_the_room_on_screen_has_a_quote() {
    let host = FakeHost::default();
    let room_id = quoting_room(&host).await;
    main_view(&host).await;
    assert_eq!(escape_bindings(&host)[0]["chord"], "escape");
    let other: CreateRoomRes = decode(
        owner_call(
            &host,
            "create_room",
            json!({"name": "other", "root_profile": "test"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    host.set_selection(Some(other.room.id.as_str()), None);
    main_view(&host).await;
    assert_eq!(escape_bindings(&host), json!([]));

    host.set_selection(Some(room_id.as_str()), None);
    main_view(&host).await;
    assert_eq!(escape_bindings(&host)[0]["action_id"], "rooms.escape");
}

#[tokio::test]
async fn escape_removes_the_quote_of_the_room_on_screen() {
    let host = FakeHost::default();
    quoting_room(&host).await;

    let escaped = act(&host, "rooms.escape", Value::Null).await;

    assert!(escaped.ok, "{:?}", escaped.message);
    let view = main_view(&host).await;
    assert!(!view.contains("Forwarding a post from"));
    assert_eq!(escape_bindings(&host), json!([]));
}

#[tokio::test]
async fn the_owners_own_post_is_forwarded_from_you_as_the_feed_says() {
    let host = FakeHost::default();
    quoting_room(&host).await;
    let view = main_view(&host).await;
    let line = &view[view.find("Forwarding a post from").unwrap()..];
    let you = crate::chat::nodes::bold(
        "you",
        nacho_contracts::ui::TextSize::Xs,
        nacho_contracts::ui::UiTone::Default,
    );
    assert!(
        line.contains(&serde_json::to_string(&you).unwrap()),
        "{line}"
    );
    assert!(!line.contains("\"owner\""), "{line}");
}
