use dyna_room::types::{Conversation, CrossRoomSource, PostCreated};
use nacho_contracts::ui::{UiActionRes, UiSurface};

use super::*;
use crate::forward::build;
use crate::models::FeedEntry;

const JAN_2_15_04: i64 = 1_704_207_840_000;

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

async fn owner_says(state: &RoomsState, host: &FakeHost, room_id: &str, body: Value) -> PostRes {
    let mut req = body;
    req["room_id"] = json!(room_id);
    decode(owner_call(state, host, "owner_post", req).await.unwrap()).unwrap()
}

async fn post_ref(host: &FakeHost, room_id: &str, text: &str) -> Value {
    let feed = store::read_feed(host, room_id, 0, None).await.unwrap();
    let entry = feed.into_iter().find(|e| e.post.text == text).unwrap();
    json!({ "seq": entry.seq, "event_id": entry.id })
}

async fn last_text(host: &FakeHost, room_id: &str) -> String {
    let feed = store::read_feed(host, room_id, 0, None).await.unwrap();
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

async fn quoting_room(state: &RoomsState, host: &FakeHost) -> String {
    let created = setup_room(state, host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(state, host, &room_id, json!({"text": "worth sharing"})).await;
    let post = post_ref(host, &room_id, "worth sharing").await;
    let chosen = act(state, host, "rooms.forward_post", post).await;
    assert!(chosen.ok, "{:?}", chosen.message);
    main_view(state, host).await;
    room_id
}

#[test]
fn the_quote_names_its_author_and_time_and_quotes_each_line() {
    let quote = build("lead", JAN_2_15_04, "first line \n\nlast", "");
    assert_eq!(
        quote,
        "> **Forwarded from lead** · Jan 2, 15:04 UTC\n>\n> first line\n>\n> last"
    );
}

#[test]
fn a_note_follows_the_quote_and_an_empty_one_adds_nothing() {
    let with_note = build("owner", JAN_2_15_04, "hello", "please look");
    assert!(with_note.ends_with("> hello\n\nplease look"));
    let blank = build("owner", JAN_2_15_04, "hello", "  ");
    assert!(blank.ends_with("> hello"));
}

#[tokio::test]
async fn a_post_from_the_same_room_is_quoted_with_its_session_name() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let lead = start_child(&state, &host, &room_id, "lead", &created.root_session.id).await;
    let input = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(lead.session.id.clone()),
        surface: Surface::Feed,
        req: PostReq {
            text: "the build is green".to_owned(),
            mentions: Vec::new(),
            reply_to: String::new(),
            end_turn: false,
        },
    };
    ops::post_message(&state, &host, input).await.unwrap();
    let post = post_ref(&host, &room_id, "the build is green").await;

    owner_says(
        &state,
        &host,
        &room_id,
        json!({"text": "ship it", "forward": post}),
    )
    .await;

    let text = last_text(&host, &room_id).await;
    assert!(text.starts_with("> **Forwarded from lead** · "));
    assert!(text.contains("\n>\n> the build is green\n\nship it"));
}

#[tokio::test]
async fn a_post_from_another_room_names_its_room_and_is_outside_text() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let entry = FeedEntry {
        id: "evt_relayed".to_owned(),
        seq: 0,
        from: Principal::Engine,
        surface: Surface::Feed,
        post: PostCreated {
            text: "over there".to_owned(),
            home: Conversation::Feed,
            mentions: Vec::new(),
            context: String::new(),
            spoken: false,
            source: Some(CrossRoomSource {
                room: "room_other".to_owned(),
                room_name: "other".to_owned(),
                session_name: "scout".to_owned(),
            }),
            hook: String::new(),
        },
        created_at_ms: JAN_2_15_04,
        deliveries: Vec::new(),
        end_turn: false,
    };
    let seq = store::append_post(&host, &room_id, &entry).await.unwrap();
    let post = json!({ "seq": seq, "event_id": "evt_relayed" });

    owner_says(
        &state,
        &host,
        &room_id,
        json!({"text": "", "forward": post}),
    )
    .await;

    let text = last_text(&host, &room_id).await;
    assert!(text.starts_with("> **Forwarded from scout in other** · "));
    assert!(text.contains("> <outside source=\"room other\" author=\"scout\">"));
    assert!(text.contains("> over there"));
}

#[tokio::test]
async fn a_dm_from_the_same_room_can_be_forwarded() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let lead = start_child(&state, &host, &room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let dm = act(
        &state,
        &host,
        "rooms.post_dm",
        json!({ "text": "just for lead" }),
    )
    .await;
    assert!(dm.ok, "{:?}", dm.message);
    let post = post_ref(&host, &room_id, "just for lead").await;

    owner_says(
        &state,
        &host,
        &room_id,
        json!({"text": "", "forward": post}),
    )
    .await;

    assert!(last_text(&host, &room_id).await.contains("> just for lead"));
}

#[tokio::test]
async fn an_unknown_post_cannot_be_forwarded() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let post = json!({ "seq": 99, "event_id": "evt_missing" });
    let req = json!({"room_id": created.room.id, "text": "", "forward": post});
    let err = owner_call(&state, &host, "owner_post", req)
        .await
        .unwrap_err();
    assert_eq!(err.code, "not_found");
}

#[tokio::test]
async fn forward_sits_beside_copy_and_quotes_the_post_in_the_composer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(&state, &host, &room_id, json!({"text": "worth sharing"})).await;
    let view = main_view(&state, &host).await;
    assert!(view.contains("rooms.forward_post"));
    assert!(view.contains("\"tooltip\":\"Forward\""));
    let post = post_ref(&host, &room_id, "worth sharing").await;

    let chosen = act(&state, &host, "rooms.forward_post", post).await;

    assert!(chosen.ok, "{:?}", chosen.message);
    let quoting = main_view(&state, &host).await;
    assert!(quoting.contains("Forwarding a post from"));
    assert!(quoting.contains("Remove forwarded post"));
    assert_eq!(escape_bindings(&host)[0]["action_id"], "rooms.escape");
}

#[tokio::test]
async fn sending_carries_the_quote_and_clears_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(&state, &host, &room_id, json!({"text": "worth sharing"})).await;
    let post = post_ref(&host, &room_id, "worth sharing").await;
    act(&state, &host, "rooms.forward_post", post).await;

    let sent = act(&state, &host, "rooms.post_text", json!({ "text": "" })).await;

    assert!(sent.ok, "{:?}", sent.message);
    assert!(
        last_text(&host, &room_id)
            .await
            .starts_with("> **Forwarded from owner** · ")
    );
    assert!(
        !main_view(&state, &host)
            .await
            .contains("Forwarding a post from")
    );
}

#[tokio::test]
async fn removing_the_quote_clears_it_and_releases_escape() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    owner_says(&state, &host, &room_id, json!({"text": "worth sharing"})).await;
    let post = post_ref(&host, &room_id, "worth sharing").await;
    act(&state, &host, "rooms.forward_post", post).await;
    main_view(&state, &host).await;
    assert_eq!(escape_bindings(&host)[0]["action_id"], "rooms.escape");

    let removed = act(&state, &host, "rooms.remove_forward", Value::Null).await;

    assert!(removed.ok, "{:?}", removed.message);
    assert!(
        !main_view(&state, &host)
            .await
            .contains("Forwarding a post from")
    );
    assert_eq!(escape_bindings(&host), json!([]));
}

#[tokio::test]
async fn escape_is_bound_only_while_the_room_on_screen_has_a_quote() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let room_id = quoting_room(&state, &host).await;
    main_view(&state, &host).await;
    assert_eq!(escape_bindings(&host)[0]["chord"], "escape");
    let other: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({"name": "other", "root_profile": "test"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    host.set_selection(Some(other.room.id.as_str()), None);
    main_view(&state, &host).await;
    assert_eq!(escape_bindings(&host), json!([]));

    host.set_selection(Some(room_id.as_str()), None);
    main_view(&state, &host).await;
    assert_eq!(escape_bindings(&host)[0]["action_id"], "rooms.escape");
}

#[tokio::test]
async fn escape_removes_the_quote_of_the_room_on_screen() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    quoting_room(&state, &host).await;

    let escaped = act(&state, &host, "rooms.escape", Value::Null).await;

    assert!(escaped.ok, "{:?}", escaped.message);
    let view = main_view(&state, &host).await;
    assert!(!view.contains("Forwarding a post from"));
    assert_eq!(escape_bindings(&host), json!([]));
}

#[tokio::test]
async fn the_owners_own_post_is_forwarded_from_you_as_the_feed_says() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    quoting_room(&state, &host).await;
    let view = main_view(&state, &host).await;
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
