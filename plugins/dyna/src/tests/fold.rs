use dyna_room::types::{Conversation, PostCreated, ReplyChannel};

use super::*;
use crate::models::{EntryDelivery, FeedEntry};

fn stored_session(host: &FakeHost, session_id: &str) -> Option<Value> {
    host.kv
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(store::NS_SESS.to_owned(), store::sess_key(session_id)))
        .cloned()
}

fn feed_len(host: &FakeHost, room_id: &str) -> usize {
    host.logs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&store::feed_stream(room_id))
        .map_or(0, Vec::len)
}

async fn post_to(state: &RoomsState, host: &FakeHost, room_id: &str, text: &str, to: &str) -> PostRes {
    decode(
        owner_call(
            state,
            host,
            "owner_post",
            json!({"room_id": room_id, "text": text, "mentions": [to]}),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_post_is_one_append_and_writes_no_session_record() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let worker_before = stored_session(&host, &worker.session.id);
    let root_before = stored_session(&host, &created.root_session.id);
    let feed_before = feed_len(&host, room_id);

    let posted = post_to(&state, &host, room_id, "hello", "@worker").await;

    assert_eq!(posted.delivered_to, vec![worker.session.id.clone()]);
    assert_eq!(feed_len(&host, room_id), feed_before + 1);
    assert_eq!(stored_session(&host, &worker.session.id), worker_before);
    assert_eq!(stored_session(&host, &created.root_session.id), root_before);
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(feed[0].deliveries.len(), 1);
    assert_eq!(feed[0].deliveries[0].to, Principal::session(&worker.session.id));
}

#[tokio::test]
async fn fold_delivers_each_entry_once_and_advances_the_watermark() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let first = post_to(&state, &host, room_id, "one", "@worker").await;
    let second = post_to(&state, &host, room_id, "two", "@worker").await;

    let rt = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;

    let seqs: Vec<u64> = rt.open_deliveries.iter().map(|d| d.seq).collect();
    assert_eq!(seqs, vec![first.seq, second.seq]);
    assert!(rt.open_deliveries.iter().all(|d| d.state == DeliveryState::Pending && d.wake));
    assert_eq!(rt.watermark, second.seq);
}

#[tokio::test]
async fn a_second_fold_changes_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let _ = post_to(&state, &host, room_id, "one", "@worker").await;

    let first = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;
    let stored = stored_session(&host, &worker.session.id);
    let second = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;

    assert_eq!(second.open_deliveries.len(), 1);
    assert_eq!(first.watermark, second.watermark);
    assert_eq!(stored_session(&host, &worker.session.id), stored);
}

#[tokio::test]
async fn a_new_session_record_does_not_redeliver_old_posts() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let _sibling = start_child(&state, &host, room_id, "sibling", &created.root_session.id).await;
    let old = post_to(&state, &host, room_id, "old", "@sibling").await;

    let late: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({"room_id": room_id, "name": "late", "parent": &created.root_session.id, "profile": "test", "brief": "go"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let rt = load_session(&state, &host, room_id, &late.session.id).await.unwrap().value;

    assert_eq!(rt.open_deliveries.len(), 1);
    assert!(rt.open_deliveries[0].seq > old.seq);
    assert_eq!(rt.watermark, rt.open_deliveries[0].seq);
}

#[tokio::test]
async fn an_entry_appended_without_dispatch_still_reaches_the_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let entry = FeedEntry {
        id: "evt_crash".to_owned(),
        seq: 0,
        from: Principal::Owner,
        surface: Surface::Feed,
        post: PostCreated {
            text: "appended then crashed".to_owned(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(&worker.session.id)],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: 1,
        deliveries: vec![EntryDelivery::wake(&worker.session.id, Surface::Feed, ReplyChannel::none())],
        end_turn: false,
        notice_kind: None,
        host_exported_paths: false,
        attachments: Vec::new(),
    };
    let seq = store::append_post(&host, room_id, &entry).await.unwrap();

    let rt = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;

    assert_eq!(rt.open_deliveries.len(), 1);
    assert_eq!(rt.open_deliveries[0].seq, seq);
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Pending);
}

#[tokio::test]
async fn a_fold_with_nothing_addressed_to_the_session_does_not_write() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let _sibling = start_child(&state, &host, room_id, "sibling", &created.root_session.id).await;
    let post = post_to(&state, &host, room_id, "not for worker", "@sibling").await;
    let before = stored_session(&host, &worker.session.id);

    let rt = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;

    assert!(rt.open_deliveries.is_empty());
    assert_eq!(rt.watermark, post.seq);
    assert_eq!(stored_session(&host, &worker.session.id), before);
}
