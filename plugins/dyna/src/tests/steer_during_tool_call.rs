use dyna_room::types::TurnOutcome;

use super::*;
use crate::models::FeedEntry;
use crate::wake::SettleRequest;

async fn post_dm(state: &RoomsState, host: &FakeHost, ids: (&str, &str), text: &str) {
    let req = json!({ "room_id": ids.0, "session_id": ids.1, "text": text });
    owner_call(state, host, "owner_dm", req).await.unwrap();
}

async fn pending(state: &RoomsState, host: &FakeHost, ids: (&str, &str)) -> Vec<String> {
    let req = json!({ "room_id": ids.0, "session_id": ids.1 });
    let entries: Vec<FeedEntry> =
        decode(owner_call(state, host, "owner_pending", req).await.unwrap()).unwrap();
    entries.into_iter().map(|e| e.post.text).collect()
}

async fn delivery_of(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    text: &str,
) -> dyna_room::types::Delivery {
    let feed = store::read_feed(host, room_id, 0, None).await.unwrap();
    let seq = feed.iter().find(|e| e.post.text == text).unwrap().seq;
    let rt = load_session(state, host, room_id, session_id)
        .await
        .unwrap()
        .value;
    rt.open_deliveries
        .into_iter()
        .find(|d| d.seq == seq)
        .unwrap()
}

async fn busy_lead(state: &RoomsState, host: &FakeHost) -> (String, String) {
    let created = setup_room(state, host).await;
    let room_id = created.room.id.clone();
    let lead = start_child(state, host, &room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    set_active_turn(state, host, &room_id, &sid, "turn_1").await;
    host.wakes.lock().unwrap().clear();
    (room_id, sid)
}

#[tokio::test]
async fn a_busy_local_session_gets_the_dm_at_its_next_step_without_a_loop_steer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, sid) = busy_lead(&state, &host).await;

    post_dm(&state, &host, (&room_id, &sid), "look here").await;

    assert!(host.loop_steers.lock().unwrap().is_empty());
    let waiting = delivery_of(&state, &host, &room_id, &sid, "look here").await;
    assert_eq!(waiting.state, DeliveryState::Pending);

    let step = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(sid.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();

    assert!(
        step.messages
            .iter()
            .any(|m| {
                m.content
                    == "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.\n\nlook here"
                    && m.visible
            })
    );
    let taken = delivery_of(&state, &host, &room_id, &sid, "look here").await;
    assert_eq!(taken.state, DeliveryState::Taken);
    assert_eq!(taken.turn.as_deref(), Some("turn_1"));
    assert!(taken.steered);
    assert!(host.loop_steers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_post_to_a_busy_session_wakes_it_and_the_wake_leaves_the_turn_alone() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, sid) = busy_lead(&state, &host).await;

    post_dm(&state, &host, (&room_id, &sid), "look here").await;
    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == &sid));
    wake::wake_session(&state, &host, &room_id, &sid)
        .await
        .unwrap();

    assert!(host.turn_reqs.lock().unwrap().is_empty());
    let waiting = delivery_of(&state, &host, &room_id, &sid, "look here").await;
    assert_eq!(waiting.state, DeliveryState::Pending);
}

async fn boxed_session() -> (RoomsState, FakeHost, String, String) {
    let config = RoomsConfig {
        remote_runtime: Some("podman".to_owned()),
        ..RoomsConfig::default()
    };
    let state = RoomsState::new(config);
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let req = json!({"room_id": &room_id, "name": "boxed", "parent": &created.root_session.id, "profile": "test", "host": "box-1"});
    let started: StartSessionRes = decode(
        owner_call(&state, &host, "owner_start_session", req)
            .await
            .unwrap(),
    )
    .unwrap();
    let sid = started.session.id;
    set_active_turn(&state, &host, &room_id, &sid, "turn_r").await;
    (state, host, room_id, sid)
}

async fn post_to_boxed(state: &RoomsState, host: &FakeHost, room_id: &str, text: &str) {
    let req = json!({"room_id": room_id, "text": text, "mentions": ["@boxed"]});
    owner_call(state, host, "owner_post", req).await.unwrap();
}

async fn state_of(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str),
    text: &str,
) -> DeliveryState {
    delivery_of(state, host, ids.0, ids.1, text).await.state
}

async fn bridge_step(state: &RoomsState, host: &FakeHost, sid: &str) -> Vec<String> {
    let payload = pre_model_payload(sid.to_owned(), 1, 1, Vec::new());
    let res = pre_model::on_pre_model_local(state, host, payload)
        .await
        .unwrap();
    res.messages.into_iter().map(|m| m.content).collect()
}

async fn settle_completed(state: &RoomsState, host: &FakeHost, room_id: &str, sid: &str) {
    let req = SettleRequest {
        room_id: room_id.to_owned(),
        session_id: sid.to_owned(),
        turn_id: "turn_r".to_owned(),
        outcome: TurnOutcome::Completed,
        cause: dyna_room::types::TurnCause::None,
        final_text: "done".to_owned(),
        error: String::new(),
    };
    wake::settle_active_turn(state, host, req).await.unwrap();
}

#[tokio::test]
async fn a_remote_bound_session_collects_the_dm_at_pre_model() {
    let (state, host, room_id, sid) = boxed_session().await;
    let ids = (room_id.as_str(), sid.as_str());

    post_to_boxed(&state, &host, &room_id, "first").await;
    assert_eq!(
        state_of(&state, &host, ids, "first").await,
        DeliveryState::Pending
    );
    let appended = bridge_step(&state, &host, &sid).await;

    assert!(
        appended.iter().any(|content| {
            content
                == "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nfirst"
        })
    );
    assert_eq!(
        state_of(&state, &host, ids, "first").await,
        DeliveryState::Sent { turn_id: 1, step: 1 }
    );
    assert!(host.loop_steers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_dm_left_at_turn_end_starts_the_next_turn() {
    let (state, host, room_id, sid) = boxed_session().await;
    let ids = (room_id.as_str(), sid.as_str());
    post_to_boxed(&state, &host, &room_id, "first").await;
    bridge_step(&state, &host, &sid).await;
    post_to_boxed(&state, &host, &room_id, "second").await;
    host.wakes.lock().unwrap().clear();

    settle_completed(&state, &host, &room_id, &sid).await;

    assert_eq!(
        state_of(&state, &host, ids, "first").await,
        DeliveryState::Sent { turn_id: 1, step: 1 }
    );
    assert_eq!(
        state_of(&state, &host, ids, "second").await,
        DeliveryState::Pending
    );
    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == &sid));
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 2,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "ok".to_owned(),
        },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, &room_id, &sid)
        .await
        .unwrap();
    let prompt = host
        .turn_reqs
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .prompt
        .clone();
    assert!(prompt.contains("second") && !prompt.contains("first"));
}

#[tokio::test]
async fn an_owner_dm_stays_pending_until_the_session_takes_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, sid) = busy_lead(&state, &host).await;
    let ids = (room_id.as_str(), sid.as_str());

    post_dm(&state, &host, ids, "look here").await;

    assert_eq!(pending(&state, &host, ids).await, vec!["look here".to_owned()]);

    pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(sid.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();

    assert!(pending(&state, &host, ids).await.is_empty());
}
