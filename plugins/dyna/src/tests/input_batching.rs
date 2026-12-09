use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::timer::ScheduleTimerReq;

use super::*;
use crate::manifest::TOPIC_ROOMS_BATCH;
use crate::ops::PostNoticeReq;

fn turn_reqs(host: &FakeHost) -> Vec<RunTurnReq> {
    host.turn_reqs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn timers(host: &FakeHost) -> Vec<ScheduleTimerReq> {
    host.timers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn wakes(host: &FakeHost) -> Vec<(String, String)> {
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn clear_logs(host: &FakeHost) {
    host.turn_reqs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    host.timers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn push_completed_turn(host: &FakeHost, session_id: &str, turn_id: u64, answer: &str) {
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

async fn finish_initial_turn(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    at_ms: i64,
) {
    host.set_now_ms(at_ms);
    let _ = owner_call(
        state,
        host,
        "owner_dm",
        json!({"room_id": room_id, "session_id": session_id, "text": "initial task"}),
    )
    .await
    .unwrap();
    push_completed_turn(host, session_id, 1, "done");
    wake::wake_session(state, host, room_id, session_id)
        .await
        .unwrap();
    assert_eq!(turn_reqs(host).len(), 1);
    clear_logs(host);
}

async fn post_from_session(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    route: (&str, &str),
    text: &str,
) {
    let (from, mention) = route;
    let input = PostInput {
        room_id: room_id.to_owned(),
        from: Principal::session(from),
        surface: Surface::Feed,
        req: PostReq {
            text: text.to_owned(),
            mentions: vec![mention.to_owned()],
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(state, host, input).await.unwrap();
}

async fn send_notice(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str),
    text: &str,
    immediate: bool,
) {
    let (room_id, target_id) = ids;
    ops::post_notice(
        state,
        host,
        PostNoticeReq {
            room_id: room_id.to_owned(),
            target_session_id: Some(target_id.to_owned()),
            text: text.to_owned(),
            notice_kind: None,
            client_id: None,
            immediate,
            attachments: Vec::new(),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn child_followup_within_batch_window_waits_then_drains_together() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, &host, room_id, "worker", root_id).await;
    finish_initial_turn(&state, &host, room_id, root_id, 1_000_000).await;

    host.set_now_ms(1_010_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&child.session.id, "@root"),
        "first update",
    )
    .await;
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    assert!(turn_reqs(&host).is_empty());
    let first = timers(&host);
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].timer_id.as_deref(),
        Some(format!("dyna.rooms.batch.{root_id}").as_str())
    );
    assert_eq!(
        (first[0].topic.as_str(), first[0].delay_ms),
        (TOPIC_ROOMS_BATCH, 50_000)
    );

    host.set_now_ms(1_025_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&child.session.id, "@root"),
        "second update",
    )
    .await;
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    assert!(turn_reqs(&host).is_empty());
    assert_eq!(timers(&host).last().unwrap().delay_ms, 35_000);

    host.set_now_ms(1_060_000);
    push_completed_turn(&host, root_id, 2, "got both");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    let reqs = turn_reqs(&host);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].prompt.contains("first update") && reqs[0].prompt.contains("second update"));
}

#[tokio::test]
async fn sibling_post_in_window_starts_at_once_with_batched_child_followup() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let lead = start_child(&state, &host, room_id, "lead", root_id).await;
    let sibling = start_child(&state, &host, room_id, "peer", root_id).await;
    let child = start_child(&state, &host, room_id, "worker", &lead.session.id).await;

    finish_initial_turn(&state, &host, room_id, &lead.session.id, 1_000_000).await;
    host.set_now_ms(1_010_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&child.session.id, "@lead"),
        "child note",
    )
    .await;
    wake::wake_session(&state, &host, room_id, &lead.session.id)
        .await
        .unwrap();
    assert!(turn_reqs(&host).is_empty());

    host.set_now_ms(1_015_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&sibling.session.id, "@lead"),
        "sibling ping",
    )
    .await;
    push_completed_turn(&host, &lead.session.id, 2, "ack");
    wake::wake_session(&state, &host, room_id, &lead.session.id)
        .await
        .unwrap();
    let reqs = turn_reqs(&host);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].prompt.contains("child note") && reqs[0].prompt.contains("sibling ping"));
}

#[tokio::test]
async fn owner_post_in_window_starts_at_once_with_batched_child_followup() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let lead = start_child(&state, &host, room_id, "lead", root_id).await;

    finish_initial_turn(&state, &host, room_id, root_id, 2_000_000).await;
    host.set_now_ms(2_005_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&lead.session.id, "@root"),
        "lead note",
    )
    .await;
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "owner urgent"}),
    )
    .await
    .unwrap();
    push_completed_turn(&host, root_id, 2, "on it");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    let reqs = turn_reqs(&host);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].prompt.contains("lead note") && reqs[0].prompt.contains("owner urgent"));
}

#[tokio::test]
async fn immediate_notice_for_own_job_end_is_not_delayed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    finish_initial_turn(&state, &host, room_id, root_id, 1_000_000).await;

    host.set_now_ms(1_005_000);
    send_notice(&state, &host, (room_id, root_id), "ci check updated", false).await;
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    assert!(turn_reqs(&host).is_empty());

    host.set_now_ms(1_010_000);
    send_notice(
        &state,
        &host,
        (room_id, root_id),
        "job j1 ended, exit 0",
        true,
    )
    .await;
    push_completed_turn(&host, root_id, 2, "handled");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    let reqs = turn_reqs(&host);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].prompt.contains("ci check updated"));
    assert!(reqs[0].prompt.contains("job j1 ended, exit 0"));
}

#[tokio::test]
async fn quiet_session_first_input_and_post_window_input_are_not_delayed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, &host, room_id, "worker", root_id).await;

    host.set_now_ms(1_000_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&child.session.id, "@root"),
        "first ever",
    )
    .await;
    push_completed_turn(&host, root_id, 1, "ok");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    assert_eq!(turn_reqs(&host).len(), 1);

    host.set_now_ms(1_060_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&child.session.id, "@root"),
        "after quiet minute",
    )
    .await;
    push_completed_turn(&host, root_id, 2, "ok");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    let reqs = turn_reqs(&host);
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].prompt.contains("after quiet minute"));
}

#[tokio::test]
async fn restart_mid_window_schedules_remaining_delay_and_wakes_on_time() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, &host, room_id, "worker", root_id).await;
    finish_initial_turn(&state, &host, room_id, root_id, 1_000_000).await;

    host.set_now_ms(1_020_000);
    post_from_session(
        &state,
        &host,
        room_id,
        (&child.session.id, "@root"),
        "mid-window result",
    )
    .await;
    clear_logs(&host);

    host.set_now_ms(1_035_000);
    let _ = wake::reconcile_startup(&state, &host).await.unwrap();
    assert!(wakes(&host).is_empty());
    let scheduled = timers(&host);
    assert_eq!(scheduled.len(), 1);
    assert_eq!(
        (scheduled[0].topic.as_str(), scheduled[0].delay_ms),
        (TOPIC_ROOMS_BATCH, 25_000)
    );

    host.set_now_ms(1_060_000);
    state.timers.on_batch(&host, scheduled[0].payload.clone()).await;
    assert_eq!(wakes(&host), vec![(room_id.clone(), root_id.clone())]);
    push_completed_turn(&host, root_id, 2, "resumed");
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();
    let reqs = turn_reqs(&host);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].prompt.contains("mid-window result"));
}

fn settle_req(
    room_id: &str,
    session_id: &str,
    turn_id: &str,
    result: Result<&str, &str>,
) -> wake::SettleRequest {
    let (outcome, final_text, error) = match result {
        Ok(text) => (dyna_room::types::TurnOutcome::Completed, text, ""),
        Err(err) => (dyna_room::types::TurnOutcome::Failed, "", err),
    };
    wake::SettleRequest {
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        turn_id: turn_id.to_owned(),
        outcome,
        cause: dyna_room::types::TurnCause::None,
        final_text: final_text.to_owned(),
        error: error.to_owned(),
    }
}

async fn start_briefed_child(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    parent_id: &str,
) -> StartSessionRes {
    let req = dyna_room::api::StartSessionReq {
        branch: None,
        repo: None,
        room_id: room_id.to_owned(),
        name: "reviewer".to_owned(),
        parent: Some(parent_id.to_owned()),
        host: String::new(),
        runtime: None,
        profile: "test".to_owned(),
        goal: String::new(),
        done_when: String::new(),
        brief: "review PR".to_owned(),
        behavior: Default::default(),
        handler_service: None,
        handler_owner: None,
        step_budget: None,
    };
    ops::start_session(state, host, Principal::session(parent_id), req)
        .await
        .unwrap()
}

#[tokio::test]
async fn child_failure_and_notice_mid_parent_turn_wake_parent_immediately_on_settle() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let child = start_briefed_child(&state, &host, room_id, root_id).await;
    host.set_now_ms(2_000_000);
    let mut parent_rt = load_session(&state, &host, room_id, root_id).await.unwrap();
    parent_rt.value.active_turn = Some(ActiveTurn {
        turn_id: "turn_parent_1".to_owned(),
        started_at_ms: 2_000_000,
        start_feed_seq: parent_rt.value.watermark,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    parent_rt.value.last_log_seq = 0;
    parent_rt.save(&host).await.unwrap();
    drop(parent_rt);

    host.set_now_ms(2_010_000);
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: child.session.id.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Failed { error: "max steps exceeded".to_owned() },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, room_id, &child.session.id).await.unwrap();
    let notice = PostNoticeReq {
        room_id: room_id.clone(),
        target_session_id: Some(root_id.clone()),
        text: "PR resident-labs/dynacho#334: CI passed.".to_owned(),
        notice_kind: None,
        client_id: None,
        immediate: false,
        attachments: Vec::new(),
    };
    ops::post_notice(&state, &host, notice).await.unwrap();
    clear_logs(&host);

    host.set_now_ms(2_050_000);
    let parent_done = settle_req(room_id, root_id, "turn_parent_1", Ok("waiting for reviewer"));
    let _ = wake::settle_active_turn(&state, &host, parent_done).await.unwrap();
    let after = load_session(&state, &host, room_id, root_id).await.unwrap().value;
    assert!(after.open_deliveries.iter().all(|d| !d.is_immediate()));
    assert!(wakes(&host).contains(&(room_id.clone(), root_id.clone())));

    push_completed_turn(&host, root_id, 2, "handled failure");
    wake::wake_session(&state, &host, room_id, root_id).await.unwrap();
    assert!(timers(&host).is_empty());
    let reqs = turn_reqs(&host);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].prompt.contains("max steps exceeded"));
    assert!(reqs[0].prompt.contains("PR resident-labs/dynacho#334: CI passed."));
}

#[tokio::test]
async fn settle_uses_feed_watermark_not_session_log_seq_for_batch_cutoff() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    host.set_now_ms(3_000_000);
    let mut rt = load_session(&state, &host, room_id, root_id).await.unwrap();
    rt.value.last_log_seq = 500;
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: "turn_hi_log".to_owned(),
        started_at_ms: 3_000_000,
        start_feed_seq: rt.value.watermark,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    rt.save(&host).await.unwrap();
    drop(rt);
    let done = settle_req(room_id, root_id, "turn_hi_log", Ok("done"));
    let _ = wake::settle_active_turn(&state, &host, done).await.unwrap();
    clear_logs(&host);

    host.set_now_ms(3_005_000);
    let notice = PostNoticeReq {
        room_id: room_id.clone(),
        target_session_id: Some(root_id.clone()),
        text: "post-turn batched notice".to_owned(),
        notice_kind: None,
        client_id: None,
        immediate: false,
        attachments: Vec::new(),
    };
    ops::post_notice(&state, &host, notice).await.unwrap();
    wake::wake_session(&state, &host, room_id, root_id).await.unwrap();
    assert!(turn_reqs(&host).is_empty(), "post-turn notice must batch even when last_log_seq >> feed seq");
    assert_eq!(timers(&host).len(), 1);
}

#[tokio::test]
async fn only_current_batch_expiry_releases_a_timer_slot() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let clock = &state.timers;
    let deadline = host.now_ms() + 10_000;
    for n in 0..63 {
        clock.schedule_batch(&host, "room", &n.to_string(), deadline).await;
    }
    let original = timers(&host)[0].payload.clone();
    clock.schedule_batch(&host, "room", "0", deadline).await;
    let replacement = timers(&host).last().unwrap().payload.clone();
    clock.on_batch(&host, original).await;
    clock.schedule_batch(&host, "room", "extra", deadline).await;
    assert_eq!(timers(&host).len(), 64, "stale expiry freed the replacement");
    assert!(wakes(&host).is_empty());

    clock.on_batch(&host, replacement.clone()).await;
    clock.schedule_batch(&host, "room", "extra", deadline).await;
    assert_eq!(timers(&host).last().unwrap().payload["session_id"], "extra");
    clock.on_batch(&host, replacement).await;
    assert_eq!(wakes(&host), [("room".into(), "0".into())]);
}

#[tokio::test]
async fn unmounted_state_cannot_wake_or_schedule_more_timers() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let deadline = host.now_ms() + 10_000;
    state.timers.schedule_batch(&host, "room", "session", deadline).await;
    let delayed = timers(&host)[0].payload.clone();
    state.timers.stop(&host).await;
    state.timers.on_batch(&host, delayed).await;
    state.timers.schedule_batch(&host, "room", "session", deadline).await;
    state.timers.schedule_tick(&host).await;
    assert_eq!(timers(&host).len(), 1);
    assert!(wakes(&host).is_empty());
}
