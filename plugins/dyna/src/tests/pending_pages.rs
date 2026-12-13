use dyna_room::settle::NoticeKind;
use dyna_session_contracts::{METHOD_INTERRUPT_PENDING, SESSION_INBOX};

use super::feed_tail::SpyHost;
use super::*;

async fn dm(state: &RoomsState, host: &FakeHost, room: &str, sid: &str, text: &str) -> PostRes {
    let input = json!({"room_id": room, "session_id": sid, "text": text});
    decode(owner_call(state, host, "owner_dm", input).await.unwrap()).unwrap()
}

#[tokio::test]
async fn queue_lists_folded_and_later_private_owner_dms_in_feed_order() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, host, room, "child", root)
        .await
        .session
        .id;
    dm(&state, host, room, &child, "folded").await;
    load_session(&state, host, room, &child).await.unwrap();
    dm(&state, host, room, root, "not for child").await;
    dm(&state, host, room, &child, "later private DM").await;

    let meta = CallMeta {
        service: SERVICE,
        method: "owner_pending",
    };
    let input = json!({"room_id": room, "session_id": child});
    let queue: Vec<FeedEntry> =
        decode(api::dispatch(&state, &paged, meta, input).await.unwrap()).unwrap();
    assert_eq!(
        queue
            .iter()
            .map(|e| e.post.text.as_str())
            .collect::<Vec<_>>(),
        ["folded", "later private DM"]
    );
}

#[tokio::test]
async fn session_inbox_interrupt_stops_on_the_first_eligible_wake_dm() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, host, room, "child", root)
        .await
        .session
        .id;
    dm(&state, host, room, root, "unrelated").await;
    let first = dm(&state, host, room, &child, "interrupt").await;
    let parent = tool_call(
        &state,
        host,
        root,
        "post",
        json!({"text":"another sender", "mentions":["@child"]}),
    )
    .await;
    assert!(parent.ok, "{}", parent.output);

    let meta = CallMeta {
        service: SESSION_INBOX,
        method: METHOD_INTERRUPT_PENDING,
    };
    let input = json!({"session_id": child, "since_ms": host.now_ms() + 1000});
    let interrupt = api::dispatch(&state, &paged, meta, input).await.unwrap();
    assert_eq!(interrupt, json!({"pending": true, "reason": "The owner"}));
    assert_eq!(
        paged.log_reads.lock().unwrap().last(),
        Some(&(first.seq - 1))
    );
}

async fn restart_notices(host: &FakeHost, room: &str) -> Vec<String> {
    store::read_feed(host, room, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.notice_kind == Some(NoticeKind::EngineRestarted))
        .map(|entry| entry.id)
        .collect()
}

#[tokio::test]
async fn startup_retry_does_not_repeat_a_restart_notice_on_a_later_page() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, host, room, "child", root)
        .await
        .session
        .id;
    set_active_turn(&state, host, room, root, "t1").await;
    dm(&state, host, room, &child, "unrelated private message").await;
    load_session(&state, host, room, &child).await.unwrap();
    *host.fail_put.lock().unwrap() = Some(store::NS_SESS.to_owned());
    assert_eq!(
        wake::reconcile_startup(&state, &paged)
            .await
            .unwrap_err()
            .code,
        "put_failed"
    );
    assert_eq!(restart_notices(host, room).await, ["t1_restart"]);

    let restarted = RoomsState::new(RoomsConfig::default());
    assert_eq!(
        wake::reconcile_startup(&restarted, &paged).await.unwrap(),
        1
    );
    assert_eq!(restart_notices(host, room).await, ["t1_restart"]);
}
