use dyna_room::api::StartSessionReq;
use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;
use crate::wake::SettleRequest;

pub(super) fn queue_ok(host: &FakeHost, session_id: &str, turn_id: u64, answer: &str) {
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: session_id.to_owned(),
            turn_id,
            step: 1,
            phase: LoopPhase::Completed {
                answer: answer.to_owned(),
            },
            steps_executed: 1,
        }));
}

pub(super) async fn start_from(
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

async fn settle_completed(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str),
    turn_id: &str,
    final_text: &str,
) {
    let req = SettleRequest {
        room_id: ids.0.to_owned(),
        session_id: ids.1.to_owned(),
        turn_id: turn_id.to_owned(),
        outcome: TurnOutcome::Completed,
        cause: TurnCause::None,
        final_text: final_text.to_owned(),
        error: String::new(),
    };
    wake::settle_active_turn(state, host, req).await.unwrap();
}

#[tokio::test]
async fn waiting_notice_wakes_parent_and_appends_one_engine_entry() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child_id = start_from(&state, &host, (room_id, root_id), "child", "do work").await;
    let grand_id = start_from(&state, &host, (room_id, &child_id), "grand", "").await;
    set_active_turn(&state, &host, room_id, &grand_id, "g_turn").await;
    host.wakes.lock().unwrap().clear();

    queue_ok(&host, &child_id, 1, "started grand");
    wake::wake_session(&state, &host, room_id, &child_id)
        .await
        .unwrap();

    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == root_id));
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let notices: Vec<&FeedEntry> = feed
        .iter()
        .filter(|e| e.post.text.contains("waiting for child grand"))
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].from, Principal::Engine);
    assert_eq!(notices[0].surface, Surface::Engine);
    assert!(notices[0].post.mentions.is_empty());
    assert!(!feed.iter().any(|e| e.from == Principal::session(&child_id)));
    let root_rt = load_session(&state, &host, room_id, root_id)
        .await
        .unwrap()
        .value;
    assert!(
        root_rt
            .open_deliveries
            .iter()
            .any(|d| d.seq == notices[0].seq && d.wake && d.surface == Surface::Session)
    );
}

#[tokio::test]
async fn waiting_notice_skips_parent_already_posted_to_in_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child_id = start_from(&state, &host, (room_id, root_id), "child", "do work").await;
    let grand_id = start_from(&state, &host, (room_id, &child_id), "grand", "").await;
    set_active_turn(&state, &host, room_id, &grand_id, "g_turn").await;
    claim_pending_as_orphan(&state, &host, room_id, &child_id, "c_turn").await;

    let mid = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(&child_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "progress".to_owned(),
            mentions: vec!["@root".to_owned()],
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(&state, &host, mid).await.unwrap();
    host.wakes.lock().unwrap().clear();

    settle_completed(&state, &host, (room_id, &child_id), "c_turn", "waiting").await;

    assert!(!host.wakes.lock().unwrap().iter().any(|(_, s)| s == root_id));
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let notice = feed
        .iter()
        .find(|e| e.post.text.contains("waiting for child grand"))
        .unwrap();
    assert_eq!(notice.from, Principal::Engine);
    assert!(notice.deliveries.is_empty());
    let root_rt = load_session(&state, &host, room_id, root_id)
        .await
        .unwrap()
        .value;
    assert!(!root_rt.open_deliveries.iter().any(|d| d.seq == notice.seq));
}

#[tokio::test]
async fn waiting_notice_skips_owner_and_keeps_replies_owed_until_non_waiting_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child_id = start_from(&state, &host, (room_id, root_id), "chat-buddy", "").await;
    set_active_turn(&state, &host, room_id, &child_id, "b_turn").await;

    owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "status?"}))
        .await
        .unwrap();
    queue_ok(&host, root_id, 1, "checking");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let notice = feed
        .iter()
        .find(|e| e.post.text.contains("waiting for child chat-buddy"))
        .unwrap();
    assert_eq!(notice.from, Principal::Engine);
    assert!(notice.deliveries.is_empty());
    assert!(!feed.iter().any(|e| e.from == Principal::session(root_id)));
    let root_rt = load_session(&state, &host, room_id, root_id)
        .await
        .unwrap()
        .value;
    assert_eq!(root_rt.replies_owed.len(), 1);
    assert_eq!(root_rt.replies_owed[0].target, Some(Principal::Owner));

    settle_completed(&state, &host, (room_id, &child_id), "b_turn", "done").await;
    let done_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(&child_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "child done".to_owned(),
            mentions: vec!["@root".to_owned()],
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(&state, &host, done_in).await.unwrap();
    host.set_now_ms(1_700_000_060_000);
    queue_ok(&host, root_id, 2, "all clear");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(feed.iter().any(|e| {
        e.from == Principal::session(root_id)
            && e.post.text == "all clear"
            && e.post.mentions == vec![Principal::Owner]
    }));
    let root_rt = load_session(&state, &host, room_id, root_id)
        .await
        .unwrap()
        .value;
    assert!(root_rt.replies_owed.is_empty());
}

#[tokio::test]
async fn mid_turn_post_still_delivers_non_empty_final_text_and_end_post_delivers_to_unmentioned_parent()
{
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    let child_id = start_from(&state, &host, (room_id, root_id), "child", "investigate").await;
    claim_pending_as_orphan(&state, &host, room_id, &child_id, "t1").await;
    let mid = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(&child_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "mid-turn update".to_owned(),
            mentions: vec!["@root".to_owned()],
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(&state, &host, mid).await.unwrap();
    host.wakes.lock().unwrap().clear();
    settle_completed(&state, &host, (room_id, &child_id), "t1", "final answer").await;
    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == root_id));
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(feed.iter().any(|e| {
        e.from == Principal::session(&child_id)
            && e.post.text == "final answer"
            && e.deliveries.iter().any(|d| d.to == Principal::session(root_id) && d.wake)
    }));

    let worker_id = start_from(&state, &host, (room_id, root_id), "worker", "ship it").await;
    claim_pending_as_orphan(&state, &host, room_id, &worker_id, "t2").await;
    let end_post = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(&worker_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "shipped to feed".to_owned(),
            mentions: Vec::new(),
            reply_to: String::new(),
            end_turn: true,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    let end_res = ops::post_message(&state, &host, end_post).await.unwrap();
    host.wakes.lock().unwrap().clear();
    settle_completed(&state, &host, (room_id, &worker_id), "t2", "").await;
    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == root_id));
    let root_rt = load_session(&state, &host, room_id, root_id).await.unwrap().value;
    assert!(root_rt.open_deliveries.iter().any(|d| d.seq == end_res.seq && d.wake && d.surface == Surface::Session));
}
