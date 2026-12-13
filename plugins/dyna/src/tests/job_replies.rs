mod notice_frame;

use dyna_room::types::{Conversation, TurnCause, TurnOutcome};
use dyna_session_contracts::{
    DeliverRes, JobCompletionStatus, JobWait, JobWaitTransition, METHOD_DELIVER,
};

use super::*;
use crate::claim::{Claim, claim_pending_steers};
use crate::wake::SettleRequest;

async fn job_notice(
    state: &RoomsState,
    host: &FakeHost,
    session_id: &str,
    id: &str,
    status: JobCompletionStatus,
) -> DeliverRes {
    let result = match status {
        JobCompletionStatus::Finished => "ended",
        JobCompletionStatus::Cancelled => "cancelled",
    };
    let outcome = crate::seams::dispatch_inbox(
        state,
        host,
        METHOD_DELIVER,
        json!({
            "session_id": session_id, "kind": "job",
            "job_completion": { "id": id, "status": status },
            "text": format!("job {id} {result}"), "wake": true, "immediate": true,
        }),
    )
    .await
    .unwrap();
    decode(outcome).unwrap()
}

fn job_wait(sid: &str, id: &str, transition: JobWaitTransition) -> JobWait {
    JobWait {
        session_id: sid.to_owned(),
        id: id.to_owned(),
        label: "a background job".to_owned(),
        transition,
        waiting: false,
    }
}

async fn register_wait(state: &RoomsState, host: &FakeHost, sid: &str, id: &str) {
    crate::job_wait::on_wait(
        state,
        host,
        &job_wait(sid, id, JobWaitTransition::Background),
    )
    .await
    .unwrap();
}

async fn settle(state: &RoomsState, host: &FakeHost, target: (&str, &str), turn: &str, text: &str) {
    let (room, sid) = target;
    wake::settle_active_turn(
        state,
        host,
        SettleRequest {
            room_id: room.to_owned(),
            session_id: sid.to_owned(),
            turn_id: turn.to_owned(),
            outcome: TurnOutcome::Completed,
            cause: TurnCause::None,
            final_text: text.to_owned(),
            error: String::new(),
        },
    )
    .await
    .unwrap();
}

async fn claim_result(
    state: &RoomsState,
    host: &FakeHost,
    target: (&str, &str),
    turn: &str,
    expected: &str,
) {
    let (room, sid) = target;
    set_active_turn(state, host, room, sid, turn).await;
    let tree = ops::load_tree(host, room).await.unwrap();
    let mut rt = load_session(state, host, room, sid).await.unwrap();
    let claimed = claim_pending_steers(
        host,
        &mut rt.value,
        &Claim {
            room_id: room,
            viewer: sid,
            tree: &tree,
            turn_id: turn,
            steered: false,
            take_queued: true,
        },
        false,
    )
    .await
    .unwrap();
    assert!(claimed.items[0].prompt.contains(expected));
    rt.save(host).await.unwrap();
    crate::job_release::release_claimed(host, room, &mut rt, &claimed.jobs).await;
}

async fn owner_dm(state: &RoomsState, host: &FakeHost, target: (&str, &str), text: &str) {
    let (room, sid) = target;
    owner_call(
        state,
        host,
        "owner_dm",
        json!({"room_id": room, "session_id": sid, "text": text}),
    )
    .await
    .unwrap();
}

async fn pause_session(state: &RoomsState, host: &FakeHost, target: (&str, &str), paused: bool) {
    let (room, sid) = target;
    owner_call(
        state,
        host,
        "set_session_paused",
        json!({"room_id": room, "session_id": sid, "paused": paused}),
    )
    .await
    .unwrap();
}

async fn has_wait(state: &RoomsState, host: &FakeHost, event: &JobWait) -> bool {
    crate::job_wait::on_wait(state, host, event).await.unwrap()
}

async fn session_replies(host: &FakeHost, target: (&str, &str)) -> Vec<FeedEntry> {
    let (room, sid) = target;
    store::read_feed(host, room, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.from == Principal::session(sid))
        .collect()
}

async fn assert_no_holds(host: &FakeHost, sid: &str) {
    assert!(crate::resp::list_holds(host, sid).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_queued_second_result_keeps_the_owner_dm_owed_until_its_notice_is_claimed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_dm(&state, &host, (room, sid), "Tell me when both jobs end.").await;
    claim_pending_as_orphan(&state, &host, room, sid, "start").await;
    register_wait(&state, &host, sid, "a").await;
    register_wait(&state, &host, sid, "b").await;
    settle(&state, &host, (room, sid), "start", "Waiting for both.").await;

    job_notice(&state, &host, sid, "a", JobCompletionStatus::Finished).await;
    claim_result(&state, &host, (room, sid), "first", "job a ended").await;
    let holds = crate::resp::list_holds(&host, sid).await.unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].id, "b");

    host.profile_runtimes
        .lock()
        .unwrap()
        .insert("test".to_owned(), "agent-cli".to_owned());
    host.account_providers.lock().unwrap().push(
        serde_json::from_value(json!({
            "id":"mock", "name":"mock", "icon":"", "service":"service.mock.cli",
            "runtime_id":"agent-cli"
        }))
        .unwrap(),
    );
    *host.runtime_steer_reply.lock().unwrap() = Some(Ok(json!({ "queued": 1 })));
    job_notice(&state, &host, sid, "b", JobCompletionStatus::Finished).await;
    assert!(host.runtime_steers.lock().unwrap().is_empty());
    settle(
        &state,
        &host,
        (room, sid),
        "first",
        "Only the first job is accounted for.",
    )
    .await;
    assert_eq!(
        host.session_events.lock().unwrap().last(),
        Some(&json!({"session_id":sid,"kind":"activity","payload":{"text":"Turn ended · waiting for 1 background job result"}}))
    );
    let rt = load_session(&state, &host, room, sid).await.unwrap().value;
    assert_eq!(rt.replies_owed.len(), 1);
    let feed = store::read_feed(&host, room, 0, None).await.unwrap();
    assert!(!feed.iter().any(|e| e.from == Principal::session(sid)));

    wake_with_answer(&state, &host, (room, sid), 3, "Both jobs ended.").await;
    let prompt = host.turn_reqs.lock().unwrap()[0].prompt.clone();
    assert!(prompt.contains("job b ended"));
    assert!(prompt.contains("Your final response goes to the owner in your DM."));
    let replies = session_replies(&host, (room, sid)).await;
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].post.home,
        Conversation::Dm {
            session: sid.clone()
        }
    );
    assert_eq!(replies[0].post.text, "Both jobs ended.");
    assert_no_holds(&host, sid).await;
}

async fn wake_with_answer(
    state: &RoomsState,
    host: &FakeHost,
    target: (&str, &str),
    turn_id: u64,
    answer: &str,
) {
    let (room, sid) = target;
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.to_owned(),
        turn_id,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: answer.to_owned(),
        },
    }));
    wake::wake_session(state, host, room, sid).await.unwrap();
}

#[tokio::test]
async fn cancelled_result_keeps_the_wait_while_paused_and_does_not_leak_into_the_next_feed_reply() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_dm(
        &state,
        &host,
        (room, sid),
        "Tell me what happens to the job.",
    )
    .await;
    claim_pending_as_orphan(&state, &host, room, sid, "start").await;
    register_wait(&state, &host, sid, "a").await;
    settle(&state, &host, (room, sid), "start", "Waiting for the job.").await;
    pause_session(&state, &host, (room, sid), true).await;
    let event = job_wait(sid, "a", JobWaitTransition::Cancelled);
    assert!(has_wait(&state, &host, &event).await);
    let res = job_notice(&state, &host, sid, "a", JobCompletionStatus::Cancelled).await;
    assert!(res.delivered && !res.woke);
    assert!(has_wait(&state, &host, &event).await);
    pause_session(&state, &host, (room, sid), false).await;
    wake_with_answer(&state, &host, (room, sid), 2, "The job was cancelled.").await;
    assert!(!has_wait(&state, &host, &event).await);
    assert!(
        host.turn_reqs.lock().unwrap()[0]
            .prompt
            .contains("job a cancelled")
    );

    owner_call(
        &state,
        &host,
        "owner_post",
        json!({
            "room_id": room, "mentions": ["root"], "text": "An unrelated question."
        }),
    )
    .await
    .unwrap();
    wake_with_answer(&state, &host, (room, sid), 3, "The unrelated answer.").await;
    let replies = session_replies(&host, (room, sid)).await;
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0].post.home,
        Conversation::Dm {
            session: sid.clone()
        }
    );
    assert_eq!(replies[0].post.text, "The job was cancelled.");
    assert_eq!(replies[1].post.home, Conversation::Feed);
    assert_eq!(replies[1].post.text, "The unrelated answer.");
}

#[tokio::test]
async fn close_hands_up_unknown_holds_but_discards_earlier_and_late_job_waits() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, parent) = (&created.room.id, &created.root_session.id);
    let session = start_child(&state, &host, room, "worker", parent)
        .await
        .session;
    register_wait(&state, &host, &session.id, "early").await;
    host.add_resp_hold(&session.id, "other_plugin_kind", "work", "handoff");
    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({
            "room_id": room, "session_id": session.id,
        }),
    )
    .await
    .unwrap();
    let replacement = start_child(&state, &host, room, "worker", parent)
        .await
        .session;
    assert_ne!(session.id, replacement.id);
    register_wait(&state, &host, &session.id, "late").await;
    for (id, status) in [
        ("early", JobCompletionStatus::Cancelled),
        ("late", JobCompletionStatus::Finished),
    ] {
        assert!(
            !job_notice(&state, &host, &session.id, id, status)
                .await
                .delivered
        );
    }
    assert_no_holds(&host, &session.id).await;
    assert_no_holds(&host, &replacement.id).await;
    let holds = crate::resp::list_holds(&host, parent).await.unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].kind, "other_plugin_kind");
    assert!(
        store::read_feed(&host, room, 0, None)
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.notice_kind.is_none())
    );
}

#[tokio::test]
async fn a_handler_receives_a_natural_result_by_id_without_a_wait_or_runtime_wake() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room = &created.room.id;
    let handler: StartSessionRes = decode(owner_call(&state, &host, "owner_start_session", json!({
        "room_id": room, "name": "wf-run", "parent": created.root_session.id, "profile": "test",
        "handler_service": "service.dyna_workflows", "handler_owner": "dyna.workflows",
    })).await.unwrap()).unwrap();
    let sid = &handler.session.id;
    register_wait(&state, &host, sid, "a").await;
    assert!(
        crate::resp::list_holds(&host, sid)
            .await
            .unwrap()
            .is_empty()
    );

    let result = job_notice(&state, &host, sid, "a", JobCompletionStatus::Finished).await;
    assert!(result.delivered && !result.woke);
    assert!(
        !job_notice(&state, &host, sid, "b", JobCompletionStatus::Cancelled)
            .await
            .delivered
    );
    {
        let calls = host.handler_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "service.dyna_workflows");
        assert_eq!(calls[0].1["session_id"], *sid);
        assert_eq!(calls[0].1["handler_owner"], "dyna.workflows");
        assert_eq!(calls[0].1["mentions"], json!(["wf-run"]));
        assert_eq!(calls[0].1["text"], "job a ended");
    }
    let runtime = load_session(&state, &host, room, sid).await.unwrap().value;
    assert_eq!(runtime.open_deliveries.len(), 1);
    assert_eq!(runtime.open_deliveries[0].state, DeliveryState::Read);
    assert!(host.wakes.lock().unwrap().is_empty());
    assert!(host.runtime_steers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_close_tree_write_keeps_the_open_sessions_job_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room = &created.room.id;
    let session = start_child(&state, &host, room, "worker", &created.root_session.id)
        .await
        .session;
    register_wait(&state, &host, &session.id, "a").await;
    *host.fail_put.lock().unwrap() = Some(store::NS_TREE.to_owned());
    let error = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({
            "room_id": room, "session_id": session.id,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "put_failed");
    let tree = ops::load_tree(&host, room).await.unwrap();
    assert_eq!(tree.sessions[&session.id].state, SessionState::Open);
    assert!(
        crate::job_wait::on_wait(
            &state,
            &host,
            &job_wait(&session.id, "a", JobWaitTransition::Cancelled)
        )
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn startup_discards_waits_and_debt_for_a_durably_closed_id() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room = &created.room.id;
    let session = start_child(&state, &host, room, "worker", &created.root_session.id)
        .await
        .session;
    let sid = &session.id;
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({
            "room_id": room, "session_id": sid, "text": "Tell me when the job ends."
        }),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, &host, room, sid, "start").await;
    register_wait(&state, &host, sid, "a").await;
    settle(&state, &host, (room, sid), "start", "Waiting for the job.").await;
    assert_eq!(
        load_session(&state, &host, room, sid)
            .await
            .unwrap()
            .value
            .replies_owed
            .len(),
        1
    );

    let mut tree = ops::load_tree(&host, room).await.unwrap();
    tree.sessions.get_mut(sid).unwrap().state = SessionState::Closed;
    store::put_tree(&host, room, &tree).await.unwrap();
    let restarted = RoomsState::new(RoomsConfig::default());
    wake::reconcile_startup(&restarted, &host).await.unwrap();
    assert!(
        crate::resp::list_holds(&host, sid)
            .await
            .unwrap()
            .is_empty()
    );
    let runtime: crate::models::SessionRuntime =
        store::get_kv(&host, store::NS_SESS, &store::sess_key(sid))
            .await
            .unwrap()
            .unwrap();
    assert!(runtime.replies_owed.is_empty());
}

#[tokio::test]
async fn pending_background_boxed_job_holds_owed_reply_until_count_drops_to_zero() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);

    owner_dm(&state, &host, (room, sid), "Run the build.").await;
    claim_pending_as_orphan(&state, &host, room, sid, "turn1").await;
    host.pending_background_jobs
        .lock()
        .unwrap()
        .insert(sid.clone(), json!({ "pending": true, "count": 1 }));
    settle(&state, &host, (room, sid), "turn1", "Waiting for build.").await;

    let rt = load_session(&state, &host, room, sid).await.unwrap().value;
    assert_eq!(rt.replies_owed.len(), 1);
    assert!(session_replies(&host, (room, sid)).await.is_empty());
    assert_eq!(
        host.session_events.lock().unwrap().last(),
        Some(&json!({"session_id":sid,"kind":"activity","payload":{"text":"Turn ended · waiting for 1 background job result"}}))
    );

    let tree = ops::load_tree(&host, room).await.unwrap();
    assert!(
        !crate::waiting::wake_stranded_owed(&host, room, &tree, sid)
            .await
            .unwrap()
    );
    let restarted = RoomsState::new(RoomsConfig::default());
    wake::reconcile_startup(&restarted, &host).await.unwrap();
    let rt = load_session(&restarted, &host, room, sid)
        .await
        .unwrap()
        .value;
    assert_eq!(rt.replies_owed.len(), 1);
    assert!(
        !crate::waiting::wake_stranded_owed(&host, room, &tree, sid)
            .await
            .unwrap()
    );

    host.pending_background_jobs
        .lock()
        .unwrap()
        .insert(sid.clone(), json!({ "pending": false, "count": 0 }));
    job_notice(&restarted, &host, sid, "job_box_1", JobCompletionStatus::Finished).await;
    wake_with_answer(&restarted, &host, (room, sid), 2, "Build finished.").await;

    let rt = load_session(&restarted, &host, room, sid)
        .await
        .unwrap()
        .value;
    assert!(rt.replies_owed.is_empty());
    let replies = session_replies(&host, (room, sid)).await;
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].post.text, "Build finished.");
}

#[tokio::test]
async fn pre_model_skips_jobs_query_with_idle_sibling_and_malformed_count_fails() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, root_id) = (&created.room.id, &created.root_session.id);
    let viewer = start_child(&state, &host, room, "viewer", root_id).await;
    let idle_sibling = start_child(&state, &host, room, "idle", root_id).await;

    set_active_turn(&state, &host, room, &viewer.session.id, "busy_turn").await;
    {
        let mut jobs = host.pending_background_jobs.lock().unwrap();
        jobs.insert(viewer.session.id.clone(), json!({ "pending": true }));
        jobs.insert(
            idle_sibling.session.id.clone(),
            json!({ "pending": true, "count": 2 }),
        );
    }
    host.pending_background_calls.lock().unwrap().clear();

    let payload = PreModelPayload {
        session_id: viewer.session.id.clone(),
        turn_id: 1,
        step: 1,
        messages: Vec::new(),
    };
    let _ = pre_model::on_pre_model_local(&state, &host, payload)
        .await
        .unwrap();
    assert!(host.pending_background_calls.lock().unwrap().is_empty());

    let err = crate::waiting::pending_background_jobs(&host, &viewer.session.id)
        .await
        .unwrap_err();
    assert_eq!(err.code, "deserialize");
}

async fn awaited_job_notice(state: &RoomsState, host: &FakeHost) -> (String, String) {
    let created = setup_room(state, host).await;
    let (room, sid) = (created.room.id, created.root_session.id);
    owner_dm(state, host, (&room, &sid), "Tell me when the job ends.").await;
    claim_pending_as_orphan(state, host, &room, &sid, "start").await;
    register_wait(state, host, &sid, "a").await;
    settle(state, host, (&room, &sid), "start", "Waiting for the job.").await;
    job_notice(state, host, &sid, "a", JobCompletionStatus::Finished).await;
    (room, sid)
}

fn pending_release(host: &FakeHost, room: &str, sid: &str, job: &str) -> Option<Value> {
    let key = crate::job_release::pending_key(sid, job);
    host.kv
        .lock()
        .unwrap()
        .get(&(crate::quota_wait::work_namespace(room), key))
        .cloned()
}

async fn owed_releases(state: &RoomsState, host: &FakeHost, room: &str, sid: &str) -> Vec<String> {
    load_session(state, host, room, sid)
        .await
        .unwrap()
        .value
        .pending_job_releases
}

async fn hold_count(host: &FakeHost, sid: &str) -> usize {
    crate::resp::list_holds(host, sid).await.unwrap().len()
}

async fn assert_released(state: &RoomsState, host: &FakeHost, room: &str, sid: &str) {
    assert!(pending_release(host, room, sid, "a").is_none());
    assert!(owed_releases(state, host, room, sid).await.is_empty());
    assert_no_holds(host, sid).await;
}

fn fail_release_key_puts(host: &FakeHost, sid: &str, times: usize) {
    host.failing_puts
        .lock()
        .unwrap()
        .insert(crate::job_release::pending_key(sid, "a"), times);
}

#[tokio::test]
async fn a_crash_after_the_claim_before_its_release_index_is_healed_on_startup() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room, sid) = awaited_job_notice(&state, &host).await;
    let key = crate::job_release::pending_key(&sid, "a");
    let namespace = crate::quota_wait::work_namespace(&room);
    let barrier = host.barrier(&format!("kv_put:{namespace}:{key}"));

    tokio::select! {
        _ = wake::wake_session(&state, &host, &room, &sid) => panic!("the claim passed its release index"),
        () = barrier.entered.notified() => {}
    }

    let restarted = RoomsState::new(RoomsConfig::default());
    assert_eq!(owed_releases(&restarted, &host, &room, &sid).await, ["a"]);
    assert!(pending_release(&host, &room, &sid, "a").is_none());
    assert_eq!(hold_count(&host, &sid).await, 1);

    wake::reconcile_startup(&restarted, &host).await.unwrap();
    assert_released(&restarted, &host, &room, &sid).await;
    assert!(host.turn_reqs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_index_write_is_rewritten_and_the_live_tick_releases_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room, sid) = awaited_job_notice(&state, &host).await;
    fail_release_key_puts(&host, &sid, 1);
    *host.unanswered_release.lock().unwrap() = Some("a".to_owned());

    wake_with_answer(&state, &host, (&room, &sid), 1, "The job ended.").await;
    assert_eq!(owed_releases(&state, &host, &room, &sid).await, ["a"]);
    assert!(pending_release(&host, &room, &sid, "a").is_some());
    assert_eq!(hold_count(&host, &sid).await, 1);
    let namespace = crate::quota_wait::work_namespace(&room);
    assert!(
        host.kv
            .lock()
            .unwrap()
            .keys()
            .all(|(ns, key)| !key.starts_with("release_pending/") || *ns == namespace)
    );

    *host.unanswered_release.lock().unwrap() = None;
    wake::on_tick(&state, &host).await;
    assert_released(&state, &host, &room, &sid).await;
    assert_eq!(host.turn_reqs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn indexed_release_retry_does_not_read_the_feed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room, sid) = awaited_job_notice(&state, &host).await;
    *host.unanswered_release.lock().unwrap() = Some("a".to_owned());
    wake_with_answer(&state, &host, (&room, &sid), 1, "The job ended.").await;
    assert!(pending_release(&host, &room, &sid, "a").is_some());
    assert_eq!(hold_count(&host, &sid).await, 1);

    *host.unanswered_release.lock().unwrap() = None;
    let before = *host.log_read_calls.lock().unwrap();
    crate::job_release::retry_pending(&state, &host, &room).await;
    assert_eq!(*host.log_read_calls.lock().unwrap(), before);
    assert_released(&state, &host, &room, &sid).await;
}

#[tokio::test]
async fn live_ticks_heal_the_release_index_after_the_claim_has_settled() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room, sid) = awaited_job_notice(&state, &host).await;
    fail_release_key_puts(&host, &sid, 2);
    *host.unanswered_release.lock().unwrap() = Some("a".to_owned());

    wake_with_answer(&state, &host, (&room, &sid), 1, "The job ended.").await;
    let settled = load_session(&state, &host, &room, &sid)
        .await
        .unwrap()
        .value;
    assert!(settled.active_turn.is_none());
    assert_eq!(settled.pending_job_releases, ["a"]);
    assert!(pending_release(&host, &room, &sid, "a").is_none());
    wake::on_tick(&state, &host).await;
    assert_eq!(hold_count(&host, &sid).await, 1);
    assert!(pending_release(&host, &room, &sid, "a").is_some());

    *host.unanswered_release.lock().unwrap() = None;
    wake::on_tick(&state, &host).await;
    assert_released(&state, &host, &room, &sid).await;
    assert_eq!(host.turn_reqs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_index_key_without_accepted_authority_is_dropped_without_releasing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room, sid) = awaited_job_notice(&state, &host).await;
    let namespace = crate::quota_wait::work_namespace(&room);
    let key = crate::job_release::pending_key(&sid, "a");
    store::put_kv(&host, &namespace, &key, &true).await.unwrap();

    wake::on_tick(&state, &host).await;
    assert!(pending_release(&host, &room, &sid, "a").is_none());
    assert_eq!(hold_count(&host, &sid).await, 1);
}

#[tokio::test]
async fn a_steered_job_result_is_owed_by_the_session_until_its_hold_is_released() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_dm(&state, &host, (room, sid), "Tell me when the job ends.").await;
    claim_pending_as_orphan(&state, &host, room, sid, "start").await;
    register_wait(&state, &host, sid, "a").await;
    settle(&state, &host, (room, sid), "start", "Waiting for the job.").await;
    set_active_turn(&state, &host, room, sid, "second").await;
    job_notice(&state, &host, sid, "a", JobCompletionStatus::Finished).await;
    let barrier = host.barrier(&format!("release:{sid}:a"));

    let payload = pre_model_payload(sid.clone(), 1, 1, Vec::new());
    tokio::select! {
        _ = pre_model::on_pre_model_local(&state, &host, payload) => panic!("the steered claim passed its release"),
        () = barrier.entered.notified() => {}
    }
    let restarted = RoomsState::new(RoomsConfig::default());
    assert_eq!(owed_releases(&restarted, &host, room, sid).await, ["a"]);
    assert!(pending_release(&host, room, sid, "a").is_some());

    let out = pre_model::on_pre_model_local(
        &restarted,
        &host,
        pre_model_payload(sid.clone(), 1, 2, Vec::new()),
    )
    .await
    .unwrap();
    assert!(
        !out.messages
            .iter()
            .any(|m| m.content.contains("job a ended"))
    );
    wake::on_tick(&restarted, &host).await;
    assert_released(&restarted, &host, room, sid).await;
}
