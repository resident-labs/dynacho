use dyna_room::api::StartSessionReq;
use dyna_room::types::{Conversation, ReplyChannel, ReplyKind, TurnCause, TurnOutcome};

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
