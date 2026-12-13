use dyna_room::settle::NoticeKind;
use dyna_room::types::{Conversation, ReplyChannel, ReplyKind, TurnCause, TurnOutcome};

use super::feed_tail::SpyHost;
use super::waiting_notice::{queue_ok, start_from};
use super::*;
use crate::wake::SettleRequest;

fn completed(room: &str, sid: &str, turn: &str, answer: &str) -> SettleRequest {
    SettleRequest {
        room_id: room.to_owned(),
        session_id: sid.to_owned(),
        turn_id: turn.to_owned(),
        outcome: TurnOutcome::Completed,
        cause: TurnCause::None,
        final_text: answer.to_owned(),
        error: String::new(),
    }
}

async fn notices(host: &FakeHost, room: &str) -> Vec<FeedEntry> {
    store::read_feed(host, room, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.notice_kind == Some(NoticeKind::BlankFinalReply))
        .collect()
}

#[tokio::test]
async fn blank_final_wakes_parent_with_engine_notice_and_no_automatic_reply() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_from(&state, host, (room, root), "child", "report back").await;
    link_call(
        &state,
        host,
        "post_notice",
        json!({"room_id":room,"target_session_id":root,"text":"earlier notice"}),
    )
    .await
    .unwrap();
    host.wakes.lock().unwrap().clear();
    queue_ok(host, &child, 1, "");
    wake::wake_session(&state, host, room, &child)
        .await
        .unwrap();
    assert_eq!(*host.wakes.lock().unwrap(), [(room.clone(), root.clone())]);
    let entries = notices(host, room).await;
    assert_eq!(entries.len(), 1);
    let notice = &entries[0];
    assert_eq!(notice.from, Principal::Engine);
    assert_eq!(notice.post.mentions, [Principal::session(root)]);
    assert_eq!(notice.deliveries.len(), 1);
    assert_eq!(notice.deliveries[0].to, Principal::session(root));
    assert_eq!(notice.deliveries[0].reply, ReplyChannel::none());
    assert!(notice.deliveries[0].wake);
    host.set_now_ms(1_700_000_060_000);
    host.wakes.lock().unwrap().clear();
    queue_ok(host, root, 2, "  ");
    wake::wake_session(&state, &paged, room, root)
        .await
        .unwrap();
    wake::wake_session(&state, &paged, room, root)
        .await
        .unwrap();
    let requests = host.turn_reqs.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].prompt.contains("earlier notice"));
    assert_eq!(requests[1].prompt.matches(&notice.post.text).count(), 1);
    assert!(requests[1].prompt.contains("as a system notice"));
    assert!(host.wakes.lock().unwrap().is_empty());
    assert_eq!(notices(host, room).await.len(), 1);
}

#[tokio::test]
async fn blank_final_private_notice_survives_settlement_replay_then_clears_on_dm_reply() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    let dm = json!({"room_id":room,"session_id":sid,"text":"private question"});
    owner_call(&state, host, "owner_dm", dm.clone())
        .await
        .unwrap();
    claim_pending_as_orphan(&state, host, room, sid, "t1").await;
    *host.fail_put.lock().unwrap() = Some(store::NS_SESS.to_owned());
    let req = || completed(room, sid, "t1", " \n\t");
    assert!(
        wake::settle_active_turn(&state, &paged, req())
            .await
            .is_err()
    );
    assert_eq!(notices(host, room).await.len(), 1);
    wake::settle_active_turn(&state, &paged, req())
        .await
        .unwrap();
    let entries = notices(host, room).await;
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.id, "t1_0");
    assert_eq!(
        entry.post.home,
        Conversation::Dm {
            session: sid.clone()
        }
    );
    assert!(!entry.is_room_feed());
    assert_eq!(entry.post.mentions, [Principal::Owner]);
    assert!(entry.deliveries.is_empty());
    let visible = owner_call(&state, host, "owner_dm_notice", dm.clone())
        .await
        .unwrap();
    assert_eq!(visible["id"], entry.id);
    assert_eq!(visible["post"]["text"], entry.post.text);
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert_blank_settled_event(host);
    owner_call(&state, host, "owner_dm", dm.clone())
        .await
        .unwrap();
    claim_pending_as_orphan(&state, host, room, sid, "t2").await;
    wake::settle_active_turn(&state, &paged, completed(room, sid, "t2", "answer"))
        .await
        .unwrap();
    assert!(
        owner_call(&state, host, "owner_dm_notice", dm)
            .await
            .unwrap()
            .is_null()
    );
}

fn assert_blank_settled_event(host: &FakeHost) {
    let settled = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
        .map(|(_, event)| event.clone())
        .collect::<Vec<_>>();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0]["final_text"], " \n\t");
    assert_eq!(settled[0]["outcome"], "completed");
}

fn owed(target: Principal, home: Conversation) -> ReplyChannel {
    ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(target),
        home,
        reply_to: String::new(),
    }
}

#[tokio::test]
async fn blank_final_matches_carried_post_by_target_and_home_without_silencing_other_replies() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_from(&state, host, (room, root), "child", "report back").await;
    let dm = Conversation::Dm {
        session: child.clone(),
    };
    owner_call(
        &state,
        host,
        "owner_dm",
        json!({"room_id":room,"session_id":child,"text":"private"}),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, host, room, &child, "t").await;
    let mut rt = load_session(&state, host, room, &child).await.unwrap();
    rt.value.replies_owed = vec![
        owed(Principal::Owner, Conversation::Feed),
        owed(Principal::Owner, dm.clone()),
    ];
    rt.save(host).await.unwrap();
    drop(rt);
    let post = PostInput {
        room_id: room.clone(),
        from: Principal::session(&child),
        surface: Surface::Feed,
        req: decode(json!({"text":"owner feed answer"})).unwrap(),
        attachments: Vec::new(),
    };
    ops::post_message(&state, host, post).await.unwrap();
    wake::settle_active_turn(&state, &paged, completed(room, &child, "t", " \t"))
        .await
        .unwrap();
    let entries = notices(host, room).await;
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|e| e.post.mentions == [Principal::Owner] && e.post.home == dm)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.post.mentions == [Principal::session(root)] && e.is_room_feed())
    );
    assert!(
        load_session(&state, host, room, &child)
            .await
            .unwrap()
            .value
            .replies_owed
            .is_empty()
    );
}

#[tokio::test]
async fn blank_final_does_not_duplicate_an_addressed_parent_post() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_from(&state, host, (room, root), "child", "report back").await;
    claim_pending_as_orphan(&state, host, room, &child, "t").await;
    ops::post_message(
        &state,
        host,
        PostInput {
            room_id: room.clone(),
            from: Principal::session(&child),
            surface: Surface::Feed,
            req: decode(json!({"text":"update","mentions":["@root"]})).unwrap(),
            attachments: Vec::new(),
        },
    )
    .await
    .unwrap();
    host.wakes.lock().unwrap().clear();
    wake::settle_active_turn(&state, &paged, completed(room, &child, "t", " \t"))
        .await
        .unwrap();
    assert!(host.wakes.lock().unwrap().is_empty());
    assert!(notices(host, room).await.is_empty());
    assert!(
        !store::read_feed(host, room, 0, None)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.post.text.trim().is_empty())
    );
}

#[tokio::test]
async fn blank_final_notifies_carried_owner_feed_but_keeps_discord_delivery_unchanged() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let discord = Conversation::Discord {
        channel: "channel".into(),
    };
    set_active_turn(&state, &host, room, root, "t").await;
    let mut rt = load_session(&state, &host, room, root).await.unwrap();
    rt.value.replies_owed = vec![
        owed(Principal::Owner, Conversation::Feed),
        owed(Principal::Owner, discord.clone()),
    ];
    rt.save(&host).await.unwrap();
    drop(rt);
    wake::settle_active_turn(&state, &host, completed(room, root, "t", " \t"))
        .await
        .unwrap();
    let entries = notices(&host, room).await;
    assert_eq!(entries.len(), 1);
    assert!(entries[0].is_room_feed());
    assert_eq!(entries[0].post.mentions, [Principal::Owner]);
    assert!(entries[0].deliveries.is_empty());
    let feed = store::read_feed(&host, room, 0, None).await.unwrap();
    let reply = feed.iter().find(|e| e.post.home == discord).unwrap();
    assert_eq!(reply.from, Principal::session(root));
    assert_eq!(reply.post.text, " \t");
}

#[tokio::test]
async fn blank_final_delivers_later_page_end_post_instead_of_waking_with_a_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_from(&state, host, (room, root), "child", "report back").await;
    claim_pending_as_orphan(&state, host, room, &child, "t").await;
    let post = ops::post_message(
        &state,
        host,
        PostInput {
            room_id: room.clone(),
            from: Principal::session(&child),
            surface: Surface::Feed,
            req: decode(json!({"text":"late end post","end_turn":true})).unwrap(),
            attachments: Vec::new(),
        },
    )
    .await
    .unwrap();
    assert!(post.seq > 1);
    host.wakes.lock().unwrap().clear();
    wake::settle_active_turn(&state, &paged, completed(room, &child, "t", " "))
        .await
        .unwrap();
    assert_eq!(*host.wakes.lock().unwrap(), [(room.clone(), root.clone())]);
    assert!(notices(host, room).await.is_empty());
    let rt = load_session(&state, host, room, root).await.unwrap();
    assert!(
        rt.value
            .open_deliveries
            .iter()
            .any(|d| d.seq == post.seq && d.wake)
    );
}

#[tokio::test]
async fn blank_final_keeps_owner_debt_for_unfolded_child_wake_on_later_page() {
    let state = RoomsState::new(RoomsConfig::default());
    let paged = SpyHost::short_pages();
    let host = &paged.inner;
    let created = setup_room(&state, host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_from(&state, host, (room, root), "child", "").await;
    owner_call(
        &state,
        host,
        "owner_post",
        json!({"room_id":room,"text":"status?"}),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, host, room, root, "t").await;
    link_call(
        &state,
        host,
        "post_notice",
        json!({"room_id":room,"target_session_id":child,"text":"child work"}),
    )
    .await
    .unwrap();
    let rt = store::get_kv::<_, crate::models::SessionRuntime>(
        host,
        store::NS_SESS,
        &store::sess_key(&child),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!crate::waiting::has_pending_wake(&rt));
    let backlog = store::read_feed(host, room, rt.watermark, None)
        .await
        .unwrap();
    let first_wake = backlog
        .iter()
        .position(|e| {
            e.deliveries
                .iter()
                .any(|d| d.to == Principal::session(&child) && d.wake)
        })
        .unwrap();
    assert!(first_wake > 0);
    let result = wake::settle_active_turn(&state, &paged, completed(room, root, "t", " \t"))
        .await
        .unwrap();
    assert!(notices(host, room).await.is_empty());
    assert!(result.waiting_notice.is_some());
    let parent = load_session(&state, host, room, root).await.unwrap();
    assert_eq!(parent.value.replies_owed.len(), 1);
    assert_eq!(parent.value.replies_owed[0].target, Some(Principal::Owner));
}
