use super::*;
use crate::ops::PostNoticeReq;

async fn post_feed(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    from: Principal,
    text_and_cid: (&str, &str),
) -> PostRes {
    let (text, cid) = text_and_cid;
    ops::post_message(
        state,
        host,
        PostInput {
            room_id: room_id.to_owned(),
            from,
            surface: Surface::Feed,
            req: PostReq {
                text: text.to_owned(),
                mentions: Vec::new(),
                reply_to: String::new(),
                end_turn: false,
                forward: None,
                client_id: Some(cid.to_owned()),
                paths: Vec::new(),
                attachments: Vec::new(),
            },
        },
    )
    .await
    .unwrap()
}

async fn post_job(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str),
    text: &str,
    client_id: &str,
) -> PostRes {
    ops::post_notice(
        state,
        host,
        PostNoticeReq {
            room_id: ids.0.to_owned(),
            target_session_id: Some(ids.1.to_owned()),
            text: text.to_owned(),
            notice_kind: None,
            client_id: Some(client_id.to_owned()),
            immediate: false,
            attachments: Vec::new(),
        },
    )
    .await
    .unwrap()
}

async fn feed_len(host: &FakeHost, room_id: &str) -> usize {
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn duplicate_client_id_post_and_job_end_notice_produce_one_delivery_and_wake() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    host.wakes.lock().unwrap().clear();

    let first = post_feed(&state, &host, room_id, Principal::Owner, ("hello", "cid-1")).await;
    let second = post_feed(&state, &host, room_id, Principal::Owner, ("hello", "cid-1")).await;
    assert_eq!(
        (second.event_id, second.seq),
        (first.event_id.clone(), first.seq)
    );
    assert_eq!(host.wakes.lock().unwrap().len(), 1);
    assert_eq!(feed_len(&host, room_id).await, 1);

    let other_from = post_feed(
        &state,
        &host,
        room_id,
        Principal::session(root_id),
        ("from root", "cid-1"),
    )
    .await;
    assert_ne!(other_from.event_id, first.event_id);
    let other_id = post_feed(&state, &host, room_id, Principal::Owner, ("two", "cid-2")).await;
    assert_ne!(other_id.event_id, first.event_id);
    assert_eq!(feed_len(&host, room_id).await, 3);

    host.wakes.lock().unwrap().clear();
    let n1 = post_job(&state, &host, (room_id, root_id), "job done", "job_end:j1").await;
    let n2 = post_job(&state, &host, (room_id, root_id), "job done", "job_end:j1").await;
    assert_eq!((n2.event_id, n2.seq), (n1.event_id, n1.seq));
    assert_eq!(host.wakes.lock().unwrap().len(), 1);
    assert_eq!(feed_len(&host, room_id).await, 4);
}
