use super::*;
use crate::ops::{CloseSessionRes, ListRoomsRes};

async fn listed_rooms(state: &RoomsState, host: &FakeHost) -> Vec<String> {
    let listed: ListRoomsRes = decode(owner_call(state, host, "list_rooms", json!({})).await.unwrap()).unwrap();
    listed.rooms.into_iter().map(|room| room.id).collect()
}

#[tokio::test]
async fn creation_with_the_tree_missing_is_not_a_room() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.fail_put.lock().unwrap() = Some(store::NS_TREE.to_owned());

    let failed = owner_call(&state, &host, "create_room", json!({"id": "room_x", "name": "x", "root_profile": "test"})).await;

    assert!(failed.is_err());
    assert!(listed_rooms(&state, &host).await.is_empty());
    let retried = owner_call(&state, &host, "create_room", json!({"id": "room_x", "name": "x", "root_profile": "test"})).await;
    assert!(retried.is_ok());
    assert_eq!(listed_rooms(&state, &host).await, vec!["room_x".to_owned()]);
}

#[tokio::test]
async fn create_room_rejects_ids_with_surrounding_whitespace() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    for id in [" room_x", "room_x ", " \t\n"] {
        let err = owner_call(
            &state,
            &host,
            "create_room",
            json!({"id": id, "name": "x", "root_profile": "test"}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_args", "room ID {id:?}");
    }
    assert!(listed_rooms(&state, &host).await.is_empty());

    for id in ["room_x", ""] {
        let created: CreateRoomRes = decode(
            owner_call(
                &state,
                &host,
                "create_room",
                json!({"id": id, "name": "x", "root_profile": "test"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        if id.is_empty() {
            assert!(created.room.id.starts_with("room_"));
            assert_ne!(created.room.id, "room_x");
        } else {
            assert_eq!(created.room.id, id);
        }
    }
}

#[tokio::test]
async fn a_legacy_rooms_key_is_migrated_to_index_keys_at_startup() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    {
        let mut kv = host.kv.lock().unwrap();
        kv.remove(&(store::NS_INDEX.to_owned(), store::room_key(&room_id)));
        kv.insert(
            (store::NS_INDEX.to_owned(), "rooms".to_owned()),
            json!([&room_id]),
        );
    }
    assert!(listed_rooms(&state, &host).await.is_empty());

    wake::reconcile_startup(&state, &host).await.unwrap();

    assert_eq!(listed_rooms(&state, &host).await, vec![room_id]);
    let legacy = (store::NS_INDEX.to_owned(), "rooms".to_owned());
    assert!(!host.kv.lock().unwrap().contains_key(&legacy));
}

#[tokio::test]
async fn a_close_that_wrote_the_tree_but_not_the_runtimes_is_repaired_at_startup() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &worker.session.id, "turn_open").await;
    *host.fail_put.lock().unwrap() = Some(store::NS_SESS.to_owned());

    let failed = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": &worker.session.id}),
    )
    .await;

    assert!(failed.is_err());
    let tree = store::get_tree(&host, room_id).await.unwrap().unwrap();
    assert_eq!(tree.sessions[&worker.session.id].state, SessionState::Closed);
    let stale = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;
    assert!(stale.active_turn.is_some());

    wake::reconcile_startup(&state, &host).await.unwrap();

    let repaired = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;
    assert!(repaired.active_turn.is_none());
    assert!(repaired.open_deliveries.is_empty());
}

#[tokio::test]
async fn a_start_that_failed_after_its_brief_leaves_no_session_and_the_next_start_gets_one_brief() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let start = json!({"room_id": room_id, "name": "late", "parent": &created.root_session.id, "profile": "test", "brief": "go"});
    *host.fail_put.lock().unwrap() = Some(store::NS_TREE.to_owned());

    let failed = owner_call(&state, &host, "owner_start_session", start.clone()).await;

    assert!(failed.is_err());
    let tree = store::get_tree(&host, room_id).await.unwrap().unwrap();
    assert!(tree.sessions.values().all(|s| s.name != "late"));
    let briefs = |feed: &[crate::models::FeedEntry]| feed.iter().filter(|e| e.surface == Surface::Session).count();
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(briefs(&feed), 1);

    let started: StartSessionRes =
        decode(owner_call(&state, &host, "owner_start_session", start).await.unwrap()).unwrap();

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(briefs(&feed), 2);
    let rt = load_session(&state, &host, room_id, &started.session.id).await.unwrap().value;
    assert_eq!(rt.open_deliveries.len(), 1);
    assert_eq!(rt.open_deliveries[0].seq, feed.last().unwrap().seq);
}

#[tokio::test]
async fn a_close_retried_after_the_hand_up_went_through_closes_the_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    let worker = start_child(&state, &host, room_id, "worker", root_id).await;
    host.add_resp_hold(root_id, "child", &worker.session.id, "worker");
    let close = json!({"room_id": room_id, "session_id": &worker.session.id});
    *host.fail_put.lock().unwrap() = Some(store::NS_TREE.to_owned());

    let failed = owner_call(&state, &host, "owner_close_session", close.clone()).await;

    assert!(failed.is_err());
    assert!(host.resp_holds.lock().unwrap()[root_id.as_str()].is_empty());

    let closed: CloseSessionRes =
        decode(owner_call(&state, &host, "owner_close_session", close).await.unwrap()).unwrap();

    assert_eq!(closed.closed, vec![worker.session.id.clone()]);
    let tree = store::get_tree(&host, room_id).await.unwrap().unwrap();
    assert_eq!(tree.sessions[&worker.session.id].state, SessionState::Closed);
}

#[tokio::test]
async fn parents_live_in_nacho_session_and_not_in_rooms_tree_storage() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    let lead = start_child(&state, &host, room_id, "lead", root_id).await;
    let worker = start_child(&state, &host, room_id, "worker", root_id).await;

    let raw = host.kv.lock().unwrap()[&(store::NS_TREE.to_owned(), store::room_key(room_id))].clone();
    for id in [root_id, &lead.session.id, &worker.session.id] {
        assert!(raw["sessions"][id].get("parent").is_none());
    }
    let sessions = host.sessions.lock().unwrap().clone();
    assert_eq!(sessions[root_id].kind, nacho_contracts::session::SessionKind::Thread);
    assert_eq!(sessions[root_id].parent_session_id, None);
    assert_eq!(sessions[&worker.session.id].kind, nacho_contracts::session::SessionKind::Subagent);
    assert_eq!(sessions[&worker.session.id].parent_session_id.as_deref(), Some(root_id.as_str()));

    owner_call(
        &state,
        &host,
        "owner_move_session",
        json!({"room_id": room_id, "session_id": &worker.session.id, "new_parent": &lead.session.id}),
    )
    .await
    .unwrap();
    let moved = host.sessions.lock().unwrap()[&worker.session.id].clone();
    assert_eq!(moved.parent_session_id.as_deref(), Some(lead.session.id.as_str()));
    let fetched: crate::models::SessionRecord = decode(
        owner_call(&state, &host, "get_session", json!({"session_id": &worker.session.id}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(fetched.parent.as_deref(), Some(lead.session.id.as_str()));
}

#[tokio::test]
async fn startup_migrates_legacy_parents_into_nacho_session_and_strips_tree_storage() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    let worker = start_child(&state, &host, room_id, "worker", root_id).await;
    host.sessions.lock().unwrap().clear();
    {
        let mut kv = host.kv.lock().unwrap();
        let entry = kv
            .get_mut(&(store::NS_TREE.to_owned(), store::room_key(room_id)))
            .unwrap();
        entry["sessions"][root_id]["parent"] = Value::Null;
        entry["sessions"][&worker.session.id]["parent"] = json!(root_id);
    }

    wake::reconcile_startup(&state, &host).await.unwrap();

    let sessions = host.sessions.lock().unwrap().clone();
    assert_eq!(sessions[root_id].parent_session_id, None);
    assert_eq!(sessions[&worker.session.id].parent_session_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(sessions[&worker.session.id].kind, nacho_contracts::session::SessionKind::Subagent);
    let raw = host.kv.lock().unwrap()[&(store::NS_TREE.to_owned(), store::room_key(room_id))].clone();
    assert!(raw["sessions"][root_id].get("parent").is_none());
    assert!(raw["sessions"][&worker.session.id].get("parent").is_none());

    wake::reconcile_startup(&state, &host).await.unwrap();
    let after = host.sessions.lock().unwrap()[&worker.session.id].clone();
    assert_eq!(after.parent_session_id.as_deref(), Some(root_id.as_str()));
}

#[tokio::test]
async fn create_room_defaults_folder_id_and_startup_migrates_legacy_rooms() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    assert_eq!(created.room.folder_id.as_deref(), Some(room_id.as_str()));

    {
        let mut kv = host.kv.lock().unwrap();
        let meta = kv
            .get_mut(&(store::NS_META.to_owned(), store::room_key(room_id)))
            .unwrap();
        meta["folder_id"] = Value::Null;
    }

    wake::reconcile_startup(&state, &host).await.unwrap();

    let migrated = store::get_meta(&host, room_id).await.unwrap().unwrap();
    assert_eq!(migrated.folder_id.as_deref(), Some(room_id.as_str()));
}
