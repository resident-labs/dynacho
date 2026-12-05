use crate::manifest::TOPIC_SESSION_CLOSED;

use super::*;

fn session_post(room_id: &str, from: &str, text: &str) -> PostInput {
    PostInput {
        room_id: room_id.to_owned(),
        from: Principal::session(from),
        surface: Surface::Feed,
        req: PostReq {
            text: text.to_owned(),
            mentions: Vec::new(),
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    }
}

#[tokio::test]
async fn a_post_cannot_append_a_feed_entry_after_close_commits() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let worker = start_child(&state, &host, &room_id, "worker", &root_id).await;
    let worker_id = worker.session.id.clone();
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": &room_id, "text": "go", "mentions": ["@worker"] }),
    )
    .await
    .unwrap();

    let barrier = host.barrier(&format!("{}.log_append", services::STORAGE));
    let close_mark = format!("emit:{TOPIC_SESSION_CLOSED}");
    let post = ops::post_message(
        &state,
        &host,
        session_post(&room_id, &worker_id, "late news"),
    );
    let close = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": &room_id, "session_id": &worker_id }),
    );
    let (post_res, close_res) = tokio::join!(post, async {
        barrier.entered.notified().await;
        tokio::join!(close, async {
            for _ in 0..2_000 {
                if host.has_marked(&close_mark) {
                    break;
                }
                tokio::task::yield_now().await;
            }
            barrier.release.notify_one();
        })
        .0
    });

    assert!(close_res.is_ok(), "close failed: {close_res:?}");
    let post_res = post_res.expect("the post should append while its session is still open");
    let marks = host.marks();
    let appended = marks
        .iter()
        .position(|mark| *mark == format!("append:{}", post_res.event_id))
        .expect("the post wrote its feed entry");
    let closed = marks
        .iter()
        .position(|mark| *mark == close_mark)
        .expect("the close committed");
    assert!(
        appended < closed,
        "the post appended its feed entry after the close committed: {marks:?}"
    );
}

#[tokio::test]
async fn a_handler_delivery_runs_without_holding_the_room_gate() {
    let state = Arc::new(RoomsState::new(RoomsConfig::default()));
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let started: StartSessionRes = decode(
        link_call(
            &state,
            &host,
            "start_session",
            json!({
                "room_id": &room_id,
                "name": "wf-run",
                "parent": &created.root_session.id,
                "profile": "test",
                "handler_service": "service.dyna_workflows",
                "handler_owner": "dyna.workflows"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    let gate_free = Arc::new(Mutex::new(None));
    let state_for_hook = Arc::clone(&state);
    let room_for_hook = room_id.clone();
    let flag = Arc::clone(&gate_free);
    *host
        .deliver_post_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move |_| {
        let free = state_for_hook
            .gate(&store::room_key(&room_for_hook))
            .try_hold_owned()
            .is_some();
        *flag.lock().unwrap_or_else(|e| e.into_inner()) = Some(free);
        Ok(json!({ "delivered": true }))
    }));

    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": &room_id, "text": "hi", "mentions": ["@wf-run"] }),
    )
    .await
    .unwrap();

    assert_eq!(host.handler_calls.lock().unwrap().len(), 1);
    assert_eq!(
        started.session.handler_service.as_deref(),
        Some("service.dyna_workflows")
    );
    assert_eq!(
        *gate_free.lock().unwrap_or_else(|e| e.into_inner()),
        Some(true),
        "the handler callback ran while the room gate was held"
    );
}

#[tokio::test]
async fn a_start_cannot_create_a_child_under_a_parent_closed_before_commit() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let lead = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let lead_id = lead.session.id.clone();
    let barrier = host.barrier(&format!("topic:{}", crate::profile::TOPIC_PROFILES_LOOKUP));

    let start = tool_call(
        &state,
        &host,
        &lead_id,
        "session",
        json!({ "action": "start", "name": "late", "profile": "test" }),
    );
    let (start_res, ()) = tokio::join!(start, async {
        barrier.entered.notified().await;
        let closed = owner_call(
            &state,
            &host,
            "owner_close_session",
            json!({ "room_id": &room_id, "session_id": &lead_id }),
        )
        .await;
        assert!(closed.is_ok(), "close failed: {closed:?}");
        barrier.release.notify_one();
    });

    assert!(
        !start_res.ok,
        "a start from a closed session must be refused: {start_res:?}"
    );
    assert_eq!(start_res.summary, "error [parent_closed]");
    let tree = store::get_tree(&host, &room_id).await.unwrap().unwrap();
    assert!(tree.sessions.values().all(|s| s.name != "late"));
}

#[tokio::test]
async fn a_start_with_an_empty_parent_cannot_create_a_child_under_a_closed_caller() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let lead = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let lead_id = lead.session.id.clone();
    let barrier = host.barrier(&format!("topic:{}", crate::profile::TOPIC_PROFILES_LOOKUP));

    let start = tool_call(
        &state,
        &host,
        &lead_id,
        "session",
        json!({ "action": "start", "name": "late", "profile": "test", "parent": "" }),
    );
    let (start_res, ()) = tokio::join!(start, async {
        barrier.entered.notified().await;
        let closed = owner_call(
            &state,
            &host,
            "owner_close_session",
            json!({ "room_id": &room_id, "session_id": &lead_id }),
        )
        .await;
        assert!(closed.is_ok(), "close failed: {closed:?}");
        barrier.release.notify_one();
    });

    assert!(
        !start_res.ok,
        "a start with an empty parent from a closed session must be refused: {start_res:?}"
    );
    assert_eq!(start_res.summary, "error [parent_closed]");
    let tree = store::get_tree(&host, &room_id).await.unwrap().unwrap();
    assert!(tree.sessions.values().all(|s| s.name != "late"));
}
