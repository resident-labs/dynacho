use dyna_room::types::{Conversation, CrossRoomSource, PostCreated};

use super::*;
use crate::forward::build;
use crate::models::FeedEntry;

const JAN_2_15_04: i64 = 1_704_207_840_000;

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
            forward: None,
            client_id: None,
            paths: Vec::new(),
        },
        attachments: Vec::new(),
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
            attachments: Vec::new(),
        },
        created_at_ms: JAN_2_15_04,
        deliveries: Vec::new(),
        end_turn: false,
        notice_kind: None,
        host_exported_paths: false,
        attachments: Vec::new(),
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
    let dm = json!({
        "room_id": room_id,
        "session_id": lead.session.id,
        "text": "just for lead"
    });
    owner_call(&state, &host, "owner_dm", dm).await.unwrap();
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

async fn entry_id(host: &FakeHost, room_id: &str, text: &str) -> String {
    let feed = store::read_feed(host, room_id, 0, None).await.unwrap();
    feed.into_iter().find(|e| e.post.text == text).unwrap().id
}

#[tokio::test]
async fn session_forwards_a_feed_post_with_and_without_a_note() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let root_id = created.root_session.id.clone();
    let lead = start_child(&state, &host, &room_id, "lead", &root_id).await;

    owner_says(&state, &host, &room_id, json!({"text": "check CI"})).await;
    let id = entry_id(&host, &room_id, "check CI").await;

    let res = tool_call(
        &state,
        &host,
        &lead.session.id,
        "post",
        json!({"forward": id, "text": "on it"}),
    )
    .await;
    assert!(res.ok);
    let with_note = last_text(&host, &room_id).await;
    assert!(with_note.starts_with("> **Forwarded from owner** · "));
    assert!(with_note.ends_with(" UTC\n>\n> check CI\n\non it"));

    let res = tool_call(
        &state,
        &host,
        &lead.session.id,
        "post",
        json!({"forward": id}),
    )
    .await;
    assert!(res.ok);
    let without_note = last_text(&host, &room_id).await;
    assert!(without_note.starts_with("> **Forwarded from owner** · "));
    assert!(without_note.ends_with(" UTC\n>\n> check CI"));
}

#[tokio::test]
async fn session_forwards_its_own_dm_but_cannot_forward_anothers_dm() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let root_id = created.root_session.id.clone();
    let lead = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let peer = start_child(&state, &host, &room_id, "peer", &root_id).await;

    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": &room_id, "session_id": &lead.session.id, "text": "secret for lead"}),
    )
    .await
    .unwrap();
    let dm_id = entry_id(&host, &room_id, "secret for lead").await;

    let ok = tool_call(
        &state,
        &host,
        &lead.session.id,
        "post",
        json!({"forward": &dm_id}),
    )
    .await;
    assert!(ok.ok);
    assert!(last_text(&host, &room_id).await.contains("> secret for lead"));

    let denied = tool_call(
        &state,
        &host,
        &peer.session.id,
        "post",
        json!({"forward": &dm_id}),
    )
    .await;
    assert!(!denied.ok);
    assert!(denied.summary.contains("forbidden"));
    assert_eq!(
        denied.output,
        "a DM post can be forwarded only from your own room"
    );
}

#[tokio::test]
async fn session_post_refuses_unknown_forward_and_empty_post() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let root_id = created.root_session.id.clone();

    let missing = tool_call(
        &state,
        &host,
        &root_id,
        "post",
        json!({"forward": "evt_missing"}),
    )
    .await;
    assert!(!missing.ok);
    assert!(missing.summary.contains("not_found"));

    let empty = tool_call(&state, &host, &root_id, "post", json!({})).await;
    assert!(!empty.ok);
    assert!(empty.summary.contains("invalid_argument"));
    assert_eq!(empty.output, "post text, paths, or a forward is required");
}

#[tokio::test]
async fn session_forwards_a_recent_post_after_the_first_page_without_a_feed_head() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let session_id = &created.root_session.id;
    owner_says(&state, &host, room_id, json!({"text": "filler"})).await;
    let mut entry = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .pop()
        .unwrap();
    for i in 0..256 {
        entry.id = format!("evt_filler_{i}");
        store::append_post(&host, room_id, &entry).await.unwrap();
    }
    entry.id = "evt_recent".to_owned();
    entry.post.text = "recent update".to_owned();
    store::append_post(&host, room_id, &entry).await.unwrap();
    store::del_kv(&host, store::NS_INDEX, &store::feed_head_key(room_id))
        .await
        .unwrap();
    assert_eq!(store::feed_head(&host, room_id).await.unwrap(), None);

    let res = tool_call(
        &state,
        &host,
        session_id,
        "post",
        json!({"forward": entry.id}),
    )
    .await;
    assert!(res.ok, "{}: {}", res.summary, res.output);
    assert!(last_text(&host, room_id).await.contains("> recent update"));
}

#[tokio::test]
async fn session_forward_enforces_exact_2000_sequence_window() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let session_id = &created.root_session.id;
    owner_says(&state, &host, room_id, json!({"text": "too old"})).await;
    let mut entry = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let too_old_id = entry.id.clone();
    entry.id = "evt_edge".to_owned();
    entry.post.text = "edge post".to_owned();
    store::append_post(&host, room_id, &entry).await.unwrap();
    for i in 0..1999 {
        entry.id = format!("evt_fill_{i}");
        entry.post.text = "filler".to_owned();
        store::append_post(&host, room_id, &entry).await.unwrap();
    }

    let excluded = tool_call(
        &state,
        &host,
        session_id,
        "post",
        json!({"forward": too_old_id}),
    )
    .await;
    assert!(!excluded.ok);
    assert!(excluded.summary.contains("not_found"));

    let included = tool_call(
        &state,
        &host,
        session_id,
        "post",
        json!({"forward": "evt_edge"}),
    )
    .await;
    assert!(included.ok, "{}: {}", included.summary, included.output);
    assert!(last_text(&host, room_id).await.contains("> edge post"));
}

#[tokio::test]
async fn session_forward_restricts_by_sequence_across_gaps() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let session_id = &created.root_session.id;
    owner_says(&state, &host, room_id, json!({"text": "ancient"})).await;
    let old = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut latest = old.clone();
    latest.id = "evt_latest".to_owned();
    latest.post.text = "latest".to_owned();
    host.logs
        .lock()
        .unwrap()
        .entry(store::feed_stream(room_id))
        .or_default()
        .push(LogEntry {
            seq: 2001,
            data: encode(&latest).unwrap(),
        });
    store::put_kv(
        &host,
        store::NS_INDEX,
        &store::feed_head_key(room_id),
        &2001u64,
    )
    .await
    .unwrap();

    let excluded = tool_call(&state, &host, session_id, "post", json!({"forward": old.id})).await;
    assert!(!excluded.ok);
    assert!(excluded.summary.contains("not_found"));

    let included = tool_call(
        &state,
        &host,
        session_id,
        "post",
        json!({"forward": "evt_latest"}),
    )
    .await;
    assert!(included.ok, "{}: {}", included.summary, included.output);
    assert!(last_text(&host, room_id).await.contains("> latest"));
}
