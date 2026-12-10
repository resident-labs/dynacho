use dyna_room::api::StartSessionReq;
use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;
use crate::wake::SettleRequest;

fn queue_ok(host: &FakeHost, session_id: &str, turn_id: u64, answer: &str) {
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

async fn mark_closed(host: &FakeHost, room_id: &str, session_id: &str) {
    let mut tree = store::get_tree(host, room_id).await.unwrap().unwrap();
    tree.sessions.get_mut(session_id).unwrap().state = SessionState::Closed;
    store::put_kv(host, store::NS_TREE, &store::room_key(room_id), &tree)
        .await
        .unwrap();
}

#[tokio::test]
async fn final_reply_to_closed_parent_escalates_to_grandparent_with_meant_for_context() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let lead_id = start_from(&state, &host, (room_id, root_id), "lead", "coordinate").await;
    let worker_id = start_from(&state, &host, (room_id, &lead_id), "worker", "do work").await;
    mark_closed(&host, room_id, &lead_id).await;
    host.wakes.lock().unwrap().clear();

    queue_ok(&host, &worker_id, 1, "worker result");
    wake::wake_session(&state, &host, room_id, &worker_id)
        .await
        .unwrap();

    let wakes = host.wakes.lock().unwrap().clone();
    assert!(wakes.iter().any(|(_, s)| s == root_id));
    assert!(!wakes.iter().any(|(_, s)| s == &lead_id));
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let reply = feed
        .iter()
        .find(|e| e.from == Principal::session(&worker_id) && e.post.text == "worker result")
        .unwrap();
    assert_eq!(reply.deliveries.len(), 1);
    assert_eq!(reply.deliveries[0].to, Principal::session(root_id));
    assert_eq!(
        reply.deliveries[0].meant_for.as_deref(),
        Some(lead_id.as_str())
    );
    assert!(!reply.deliveries[0].why.is_empty());

    host.turn_reqs.lock().unwrap().clear();
    queue_ok(&host, root_id, 2, "ack");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    let prompt = &host.turn_reqs.lock().unwrap()[0].prompt;
    assert!(prompt.contains(
        "[Dyna] From \"worker\", as a session brief or result. For lead, which can't receive ("
    ));
    assert!(prompt.contains("worker result"));
}

#[tokio::test]
async fn waiting_notice_escalates_past_closed_parent() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let lead_id = start_from(&state, &host, (room_id, root_id), "lead", "coordinate").await;
    let worker_id = start_from(&state, &host, (room_id, &lead_id), "worker", "delegate").await;
    let sub_id = start_from(&state, &host, (room_id, &worker_id), "sub", "").await;
    set_active_turn(&state, &host, room_id, &sub_id, "s_turn").await;
    mark_closed(&host, room_id, &lead_id).await;
    host.wakes.lock().unwrap().clear();

    queue_ok(&host, &worker_id, 1, "started sub");
    wake::wake_session(&state, &host, room_id, &worker_id)
        .await
        .unwrap();
    let wakes = host.wakes.lock().unwrap().clone();
    assert!(wakes.iter().any(|(_, s)| s == root_id));
    assert!(!wakes.iter().any(|(_, s)| s == &lead_id));
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let notice = feed
        .iter()
        .find(|e| e.post.text.contains("waiting for child sub"))
        .unwrap();
    assert_eq!(notice.deliveries.len(), 1);
    assert_eq!(notice.deliveries[0].to, Principal::session(root_id));
    assert_eq!(
        notice.deliveries[0].meant_for.as_deref(),
        Some(lead_id.as_str())
    );
    assert_eq!(notice.deliveries[0].why, "closed");
}

#[tokio::test]
async fn end_post_escalates_past_closed_parent() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let lead_id = start_from(&state, &host, (room_id, root_id), "lead", "coordinate").await;
    let finisher_id = start_from(&state, &host, (room_id, &lead_id), "finisher", "ship").await;
    claim_pending_as_orphan(&state, &host, room_id, &finisher_id, "f_turn").await;
    mark_closed(&host, room_id, &lead_id).await;

    let end_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(&finisher_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "shipped".to_owned(),
            mentions: Vec::new(),
            reply_to: String::new(),
            end_turn: true,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    let end_res = ops::post_message(&state, &host, end_in).await.unwrap();
    host.wakes.lock().unwrap().clear();
    let req = SettleRequest {
        room_id: room_id.clone(),
        session_id: finisher_id,
        turn_id: "f_turn".to_owned(),
        outcome: TurnOutcome::Completed,
        cause: TurnCause::None,
        final_text: String::new(),
        error: String::new(),
    };
    wake::settle_active_turn(&state, &host, req).await.unwrap();
    let wakes = host.wakes.lock().unwrap().clone();
    assert!(wakes.iter().any(|(_, s)| s == root_id));
    assert!(!wakes.iter().any(|(_, s)| s == &lead_id));
    let root_rt = load_session(&state, &host, room_id, root_id)
        .await
        .unwrap()
        .value;
    assert!(root_rt.open_deliveries.iter().any(|d| {
        d.seq == end_res.seq
            && d.wake
            && d.meant_for.as_deref() == Some(lead_id.as_str())
            && d.why == "closed"
    }));
}
