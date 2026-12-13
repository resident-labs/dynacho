use dyna_room::api::StartSessionReq;
use dyna_room::types::{
    Conversation, Delivery, DeliveryTiming, ReplyChannel, ReplyKind, TurnCause, TurnOutcome,
};

use super::*;
use crate::wake::SettleRequest;

async fn start_from(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str),
    name: &str,
    brief: &str,
) -> String {
    let (room_id, parent_id) = ids;
    let req = StartSessionReq {
        branch: None,
        repo: None,
        room_id: room_id.to_owned(),
        name: name.to_owned(),
        parent: Some(parent_id.to_owned()),
        host: String::new(),
        runtime: None,
        profile: "test".to_owned(),
        goal: String::new(),
        done_when: String::new(),
        brief: brief.to_owned(),
        behavior: Default::default(),
        handler_service: None,
        handler_owner: None,
        step_budget: None,
    };
    ops::start_session(state, host, Principal::session(parent_id), req)
        .await
        .unwrap()
        .session
        .id
}

async fn setup_parent_turn() -> (RoomsState, FakeHost, String, String, String) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id, created.root_session.id);
    let parent_id = start_from(&state, &host, (&room_id, &root_id), "parent", "work").await;
    claim_pending_as_orphan(&state, &host, &room_id, &parent_id, "p_turn").await;
    (state, host, room_id, root_id, parent_id)
}

async fn settle_expect_waiting(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    parent_id: &str,
    root_id: &str,
) {
    let req = SettleRequest {
        room_id: room_id.to_owned(),
        session_id: parent_id.to_owned(),
        turn_id: "p_turn".to_owned(),
        outcome: TurnOutcome::Completed,
        cause: TurnCause::None,
        final_text: "delegated".to_owned(),
        error: String::new(),
    };
    let out = wake::settle_active_turn(state, host, req).await.unwrap();
    assert!(
        out.waiting_notice
            .as_deref()
            .is_some_and(|n| n.contains("waiting for child child"))
    );
    let rt = load_session(state, host, room_id, parent_id)
        .await
        .unwrap()
        .value;
    assert_eq!(rt.replies_owed.len(), 1);
    assert_eq!(rt.replies_owed[0].target, Some(Principal::session(root_id)));
}

#[tokio::test]
async fn waiting_notice_counts_briefed_child_child_jobs_and_child_owed_replies() {
    let (state, host, room_id, root_id, parent_id) = setup_parent_turn().await;
    let _child_id = start_from(&state, &host, (&room_id, &parent_id), "child", "do task").await;
    settle_expect_waiting(&state, &host, &room_id, &parent_id, &root_id).await;

    let (state, host, room_id, root_id, parent_id) = setup_parent_turn().await;
    let child_id = start_from(&state, &host, (&room_id, &parent_id), "child", "").await;
    host.add_resp_hold(&child_id, "job", "j1", "build");
    settle_expect_waiting(&state, &host, &room_id, &parent_id, &root_id).await;

    let (state, host, room_id, root_id, parent_id) = setup_parent_turn().await;
    let child_id = start_from(&state, &host, (&room_id, &parent_id), "child", "").await;
    let mut child_rt = load_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    child_rt.value.replies_owed.push(ReplyChannel {
        kind: ReplyKind::Post,
        target: Some(Principal::session(&parent_id)),
        home: Conversation::Feed,
        reply_to: String::new(),
    });
    child_rt.save(&host).await.unwrap();
    drop(child_rt);
    settle_expect_waiting(&state, &host, &room_id, &parent_id, &root_id).await;
}

#[tokio::test]
async fn tick_wakes_session_with_stranded_owed_reply_when_waited_work_vanishes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child_id = start_from(&state, &host, (room_id, root_id), "child", "").await;
    let mut child_rt = load_session(&state, &host, room_id, &child_id)
        .await
        .unwrap();
    child_rt.value.replies_owed.push(ReplyChannel {
        kind: ReplyKind::Post,
        target: Some(Principal::session(root_id)),
        home: Conversation::Feed,
        reply_to: String::new(),
    });
    child_rt.save(&host).await.unwrap();
    drop(child_rt);
    host.wakes.lock().unwrap().clear();

    wake::on_tick(&state, &host).await;
    assert!(
        host.wakes
            .lock()
            .unwrap()
            .iter()
            .any(|(_, s)| s == &child_id)
    );
    let count_notices = |feed: &[FeedEntry]| {
        feed.iter()
            .filter(|e| {
                e.from == Principal::Engine
                    && e.surface == Surface::Engine
                    && e.deliveries
                        .iter()
                        .any(|d| d.to == Principal::session(&child_id) && d.wake)
            })
            .count()
    };
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(count_notices(&feed), 1);

    wake::on_tick(&state, &host).await;
    let feed_after = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(count_notices(&feed_after), 1);
}

const OWED_NOTICE_PREFIX: &str = "What you were waiting for is gone";

async fn owe_reply(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    target: Principal,
) {
    let mut rt = load_session(state, host, room_id, session_id)
        .await
        .unwrap();
    rt.value.replies_owed = vec![ReplyChannel {
        kind: ReplyKind::Post,
        target: Some(target),
        home: Conversation::Feed,
        reply_to: String::new(),
    }];
    rt.save(host).await.unwrap();
}

async fn owed_notice_count(host: &FakeHost, room_id: &str, session_id: &str) -> usize {
    let feed = store::read_feed(host, room_id, 0, None).await.unwrap();
    feed.iter()
        .filter(|e| {
            e.from == Principal::Engine
                && e.surface == Surface::Engine
                && e.post.text.starts_with(OWED_NOTICE_PREFIX)
                && e.deliveries
                    .iter()
                    .any(|d| d.to == Principal::session(session_id) && d.wake)
        })
        .count()
}

async fn setup_owed_root() -> (RoomsState, FakeHost, String, String, String) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id, created.root_session.id);
    let child_id = start_from(&state, &host, (&room_id, &root_id), "child", "").await;
    owe_reply(&state, &host, &room_id, &root_id, Principal::Owner).await;
    host.wakes.lock().unwrap().clear();
    (state, host, room_id, root_id, child_id)
}

async fn give_pending_wake(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
) {
    let mut rt = load_session(state, host, room_id, session_id)
        .await
        .unwrap();
    rt.value.open_deliveries.push(Delivery {
        seq: 0,
        to: Principal::session(session_id),
        surface: Surface::Engine,
        reply: ReplyChannel::none(),
        wake: true,
        timing: DeliveryTiming::Immediate,
        state: DeliveryState::Pending,
        turn: None,
        meant_for: None,
        why: String::new(),
        steered: false,
        attachment_claimed: Default::default(),
    });
    rt.save(host).await.unwrap();
}

#[tokio::test]
async fn tick_keeps_owed_reply_when_a_descendant_is_still_working() {
    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    let grand_id = start_from(&state, &host, (&room_id, &child_id), "grand", "").await;
    set_active_turn(&state, &host, &room_id, &grand_id, "g_turn").await;
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 0);

    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    let grand_id = start_from(&state, &host, (&room_id, &child_id), "grand", "").await;
    host.add_resp_hold(&grand_id, "shell_job", "j1", "build");
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 0);

    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    let grand_id = start_from(&state, &host, (&room_id, &child_id), "grand", "").await;
    give_pending_wake(&state, &host, &room_id, &grand_id).await;
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 0);
}

#[tokio::test]
async fn tick_keeps_owed_reply_when_the_working_session_is_the_sixty_fifth_descendant() {
    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    for n in 1..64 {
        start_from(&state, &host, (&room_id, &root_id), &format!("idle{n}"), "").await;
    }
    let worker_id = start_from(&state, &host, (&room_id, &child_id), "worker", "").await;
    set_active_turn(&state, &host, &room_id, &worker_id, "w_turn").await;
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 0);
}

#[tokio::test]
async fn tick_wakes_owed_reply_when_only_standby_holds_are_tracked() {
    for (kind, id) in [
        ("pr", "owner/repo#7"),
        ("issue", "owner/repo#8"),
        ("goal", "room:g1"),
        ("question", "q1"),
    ] {
        let (state, host, room_id, root_id, _child_id) = setup_owed_root().await;
        host.add_resp_hold(&root_id, kind, id, "tracked");
        wake::on_tick(&state, &host).await;
        assert_eq!(
            owed_notice_count(&host, &room_id, &root_id).await,
            1,
            "hold kind {kind}"
        );
    }

    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    host.add_resp_hold(&child_id, "pr", "owner/repo#9", "CI");
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 1);
}

#[tokio::test]
async fn tick_wakes_owed_reply_when_the_awaited_child_closed_and_a_pr_hold_stands() {
    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    host.add_resp_hold(&root_id, "pr", "owner/repo#11", "review");
    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": child_id }),
    )
    .await
    .unwrap();
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 1);
}

#[tokio::test]
async fn tick_wakes_genuine_stranded_owed_reply() {
    let (state, host, room_id, root_id, _child_id) = setup_owed_root().await;
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 1);

    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    host.add_resp_hold(&root_id, "child", &child_id, "child");
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 1);

    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    let _grand = start_from(&state, &host, (&room_id, &child_id), "grand", "").await;
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 1);

    let (state, host, room_id, root_id, child_id) = setup_owed_root().await;
    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": child_id }),
    )
    .await
    .unwrap();
    wake::on_tick(&state, &host).await;
    assert_eq!(owed_notice_count(&host, &room_id, &root_id).await, 1);
}

#[tokio::test]
async fn settled_turn_replies_when_the_child_holds_only_a_goal() {
    let (state, host, room_id, root_id, parent_id) = setup_parent_turn().await;
    let child_id = start_from(&state, &host, (&room_id, &parent_id), "child", "").await;
    host.add_resp_hold(&child_id, "goal", "room:g1", "goal");
    let req = SettleRequest {
        room_id: room_id.clone(),
        session_id: parent_id.clone(),
        turn_id: "p_turn".to_owned(),
        outcome: TurnOutcome::Completed,
        cause: TurnCause::None,
        final_text: "delegated".to_owned(),
        error: String::new(),
    };
    let out = wake::settle_active_turn(&state, &host, req).await.unwrap();
    assert!(out.waiting_notice.is_none());
    assert_eq!(out.replies.len(), 1);
    assert_eq!(
        out.replies[0].reply.target,
        Some(Principal::session(&root_id))
    );
    assert!(out.next_owed.is_empty());
}
