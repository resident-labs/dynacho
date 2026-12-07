use dyna_room::types::DeliveryState;
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::topics;
use serde_json::Value;

use super::*;

fn timed_quota(retry_at_ms: i64) -> Value {
    json!({ "kind": "timed_quota", "retry_at_ms": retry_at_ms })
}

fn not_deferred() -> Value {
    json!({ "kind": "not_deferred" })
}

async fn owner_dm(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    text: &str,
) {
    owner_call(
        state,
        host,
        "owner_dm",
        json!({ "room_id": room_id, "session_id": session_id, "text": text }),
    )
    .await
    .unwrap();
}

fn queue_turn(host: &FakeHost, session_id: &str, turn_id: u64, answer: &str) {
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

async fn runtime_wait(host: &FakeHost, session_id: &str) -> Value {
    let value = store::get_kv::<_, Value>(host, store::NS_SESS, &store::sess_key(session_id))
        .await
        .unwrap()
        .unwrap_or(Value::Null);
    value
        .get("availability_wait")
        .cloned()
        .unwrap_or(Value::Null)
}

async fn listed_deferred(state: &RoomsState, host: &FakeHost, room_id: &str) -> Value {
    let listed = owner_call(state, host, "list_sessions", json!({ "room_id": room_id }))
        .await
        .unwrap();
    listed["sessions"]
        .as_array()
        .and_then(|sessions| sessions.first())
        .and_then(|session| session.get("deferred").cloned())
        .unwrap_or(Value::Null)
}

fn quota_redraws(host: &FakeHost) -> Vec<Value> {
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(topic, data)| {
            topic == topics::UI_UPDATED
                && data
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with("quota"))
        })
        .map(|(_, data)| data.clone())
        .collect()
}

fn feed_texts(entries: &[FeedEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| entry.post.text.clone())
        .collect()
}

fn turn_requests(host: &FakeHost) -> Vec<nacho_contracts::agent::RunTurnReq> {
    host.turn_reqs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn assert_nothing_started(host: &FakeHost) {
    assert!(
        turn_requests(host).is_empty(),
        "a deferred start must not dispatch a turn"
    );
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "a deferred start must not touch a sandbox"
    );
    assert!(
        !host
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED),
        "a deferred start must not settle a turn"
    );
}

fn availability_delay(host: &FakeHost) -> Option<u64> {
    host.availability_timers()
        .last()
        .map(|timer| timer.delay_ms)
}

#[tokio::test]
async fn a_timed_quota_reply_defers_the_start_and_keeps_the_input_queued() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    let asks = host.availability_asks();
    assert_eq!(
        asks.len(),
        1,
        "every fresh start asks the accounts service first: {asks:?}"
    );
    assert_eq!(asks[0]["provider_id"], "mock");
    assert_eq!(asks[0]["model"], "default");
    assert_eq!(asks[0]["session_id"], root_id);
    assert_eq!(asks[0]["continuing"], false);
    assert!(
        asks[0]["previous_account_id"].is_null() && asks[0]["requested_account_id"].is_null(),
        "a session with no admitted turn carries no account selector: {asks:?}"
    );
    assert!(asks[0]["excluded_account_id"].is_null(), "{asks:?}");
    assert_nothing_started(&host);
    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    assert_eq!(feed_texts(&feed), vec!["go".to_owned()]);
    assert!(feed.iter().all(|entry| entry.from == Principal::Owner));

    let runtime = load_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap()
        .value;
    assert!(runtime.active_turn.is_none());
    assert!(
        runtime
            .open_deliveries
            .iter()
            .any(|delivery| delivery.state == DeliveryState::Pending && delivery.wake),
        "the owner's message stays queued for when the quota clears"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    assert_eq!(runtime_wait(&host, &root_id).await["provider_id"], "mock");

    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "one retry timer is armed: {timers:?}");
    assert_eq!(
        timers[0].timer_id.as_deref(),
        Some(format!("dyna.rooms.availability.{root_id}").as_str())
    );
    assert_eq!(timers[0].delay_ms, 3_600_000);
    assert_eq!(timers[0].payload["session_id"], root_id);

    let listed = listed_deferred(&state, &host, &room_id).await;
    assert_eq!(listed["retry_at_ms"], retry_at);
    assert_eq!(listed["provider_id"], "mock");
    assert_eq!(
        quota_redraws(&host).len(),
        1,
        "entering the wait redraws once"
    );
}

#[tokio::test]
async fn repeated_posts_recheck_without_claiming_the_input_or_posting_an_error() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "first").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();

    for text in ["second", "third", "fourth"] {
        owner_dm(&state, &host, &room_id, &root_id, text).await;
        wake::wake_session(&state, &host, &room_id, &root_id)
            .await
            .unwrap();
    }

    assert_eq!(
        host.availability_asks().len(),
        4,
        "every wake rechecks availability while the wait is open"
    );
    assert!(turn_requests(&host).is_empty());
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    assert_eq!(
        feed_texts(&feed),
        vec![
            "first".to_owned(),
            "second".to_owned(),
            "third".to_owned(),
            "fourth".to_owned()
        ],
        "a stall posts nothing into the feed"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    let timers = host.availability_timers();
    assert_eq!(timers.len(), 4, "each recheck rearms the one timer");
    assert!(timers.iter().all(|timer| timer.delay_ms == 3_600_000));
    assert!(
        quota_redraws(&host).is_empty(),
        "an unchanged wait does not redraw"
    );
}

#[tokio::test]
async fn the_retry_time_resumes_once_when_the_quota_clears() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.set_availability_default(not_deferred());
    host.set_now_ms(retry_at);
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert_eq!(turn_requests(&host).len(), 1);
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
    assert_eq!(listed_deferred(&state, &host, &room_id).await, Value::Null);
    assert_eq!(
        quota_redraws(&host).len(),
        2,
        "leaving the wait redraws once"
    );

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the second wake has nothing left to claim"
    );
}

#[tokio::test]
async fn an_early_lift_resumes_once_before_the_retry_time() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the wake before the retry time must not start a turn"
    );

    host.set_availability_default(not_deferred());
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert_eq!(turn_requests(&host).len(), 1);
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

#[tokio::test]
async fn a_failed_lookup_starts_the_turn_as_usual() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.fail_availability("the accounts service is not answering");
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    queue_turn(&host, &root_id, 1, "done");

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert_eq!(
        turn_requests(&host).len(),
        1,
        "a failed lookup is normal flow"
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
    assert!(host.availability_timers().is_empty());
}

#[tokio::test]
async fn the_retry_timer_a_lift_and_a_new_post_resume_the_session_once() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.set_availability_default(not_deferred());
    owner_dm(&state, &host, &room_id, &root_id, "still there?").await;
    queue_turn(&host, &root_id, 1, "done");
    let (a, b, c) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        wake::wake_session(&state, &host, &room_id, &root_id),
        wake::wake_session(&state, &host, &room_id, &root_id),
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();

    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the timer, the lift and a posting that arrive together start one turn"
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

#[tokio::test]
async fn a_reply_that_moves_the_reset_rewrites_the_wait_and_its_timer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let first = host.now_ms() + 3_600_000;
    let earlier = host.now_ms() + 900_000;
    let later = host.now_ms() + 5_400_000;
    host.push_availability(timed_quota(first));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], first);
    assert_eq!(availability_delay(&host), Some(3_600_000));

    host.push_availability(timed_quota(earlier));
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], earlier);
    assert_eq!(
        availability_delay(&host),
        Some(900_000),
        "an earlier reply shortens the timer"
    );

    host.push_availability(timed_quota(later));
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        runtime_wait(&host, &root_id).await["retry_at_ms"],
        later,
        "the latest reply is what the row advertises, never a stale earlier time"
    );
    assert_eq!(availability_delay(&host), Some(5_400_000));
    assert!(
        turn_requests(&host).is_empty(),
        "usage that is still spent starts no turn"
    );
    assert_eq!(
        quota_redraws(&host).len(),
        3,
        "every deadline the row shows is redrawn"
    );
}

#[tokio::test]
async fn a_deferred_provider_leaves_another_provider_untouched() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("other".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability("mock", timed_quota(retry_at));
    host.set_availability("other-provider", not_deferred());
    let other: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": &room_id, "name": "other", "parent": &root_id, "profile": "other" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let other_id = other.session.id.clone();
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    owner_dm(&state, &host, &room_id, &other_id, "go").await;

    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    queue_turn(&host, &other_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    wake::wake_session(&state, &host, &room_id, &other_id)
        .await
        .unwrap();

    let requests = turn_requests(&host);
    assert_eq!(requests.len(), 1, "only the provider with quota starts");
    assert_eq!(requests[0].session_id, other_id);
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    assert_eq!(runtime_wait(&host, &other_id).await, Value::Null);
}

#[tokio::test]
async fn a_deferred_wait_survives_a_restart_and_rechecks_at_once() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    host.availability_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();

    let restarted = RoomsState::new(RoomsConfig::default());
    host.timers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let recovered = wake::reconcile_startup(&restarted, &host).await.unwrap();
    assert_eq!(recovered, 0);

    let timers = host.availability_timers();
    assert_eq!(
        timers.len(),
        1,
        "the stored wait rechecks on startup: {timers:?}"
    );
    assert!(
        timers[0].delay_ms <= 1_000,
        "startup re-probes at once instead of trusting the stored time: {timers:?}"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);

    wake::wake_session(&restarted, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(host.availability_asks().len(), 1, "the restart rechecks");
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    assert!(
        turn_requests(&host).is_empty(),
        "a restart does not start early"
    );

    host.set_availability_default(not_deferred());
    host.set_now_ms(retry_at);
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&restarted, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(turn_requests(&host).len(), 1);
}

#[tokio::test]
async fn a_clear_while_rooms_was_down_is_seen_on_the_restart_recheck() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.set_availability_default(not_deferred());
    let restarted = RoomsState::new(RoomsConfig::default());
    host.timers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    wake::reconcile_startup(&restarted, &host).await.unwrap();
    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "startup arms one recheck: {timers:?}");
    assert!(timers[0].delay_ms <= 1_000, "{timers:?}");
    queue_turn(&host, &root_id, 1, "done");

    wake::wake_session(&restarted, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the cleared quota resumes at once"
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

#[tokio::test]
async fn a_clear_between_the_probe_and_the_registration_leaves_no_stale_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.push_availability(timed_quota(host.now_ms() + 7_200_000));
    let barrier = host.barrier(&format!("{}.kv_put", services::STORAGE));
    let (woke, observed) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let entered = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                barrier.entered.notified(),
            )
            .await
            .is_ok();
            assert_eq!(
                host.availability_asks().len(),
                2,
                "the clear lands after the probe, not before it"
            );
            assert_eq!(
                runtime_wait(&host, &root_id).await["retry_at_ms"],
                host.now_ms() + 3_600_000,
                "the new registration has not reached storage yet"
            );
            crate::availability::on_limit_cleared(&state, &host).await;
            host.set_availability_default(not_deferred());
            queue_turn(&host, &root_id, 1, "done");
            barrier.release.notify_one();
            entered
        }
    );

    assert!(
        observed,
        "the wait is registered through a storage write the clear can interrupt"
    );
    woke.unwrap();
    assert_eq!(
        runtime_wait(&host, &root_id).await,
        Value::Null,
        "a wait written under a cleared signal is dropped"
    );
    assert!(
        turn_requests(&host).is_empty(),
        "the raced registration does not start the turn itself"
    );
    fire_recheck(&state, &host, &room_id, &root_id).await;
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the recheck finds the quota clear and starts the turn"
    );
}

#[tokio::test]
async fn closing_a_deferred_session_clears_the_wait_and_its_timer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let child = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let child_id = child.session.id.clone();
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &child_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &child_id).await["provider_id"], "mock");

    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": &room_id, "session_id": &child_id }),
    )
    .await
    .unwrap();

    assert_eq!(runtime_wait(&host, &child_id).await, Value::Null);
    assert!(
        host.timer_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|id| id == &format!("dyna.rooms.availability.{child_id}")),
        "the retry timer is cancelled with the session"
    );
    host.set_availability_default(not_deferred());
    wake::wake_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    assert!(turn_requests(&host).is_empty());
}

#[tokio::test]
async fn closing_during_the_probe_leaves_no_wait_behind() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let child = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let child_id = child.session.id.clone();
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &child_id, "go").await;
    let barrier = host.barrier("service.dyna_accounts.start_availability");

    let (woke, probe_ran) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &child_id),
        async {
            let entered = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                barrier.entered.notified(),
            )
            .await
            .is_ok();
            owner_call(
                &state,
                &host,
                "owner_close_session",
                json!({ "room_id": &room_id, "session_id": &child_id }),
            )
            .await
            .unwrap();
            barrier.release.notify_one();
            entered
        }
    );

    assert!(
        probe_ran,
        "the start asks availability before it claims the input"
    );
    woke.unwrap();
    assert_eq!(runtime_wait(&host, &child_id).await, Value::Null);
    assert!(host.availability_timers().is_empty());
    assert!(turn_requests(&host).is_empty());
}

#[tokio::test]
async fn the_probe_carries_the_exact_account_the_profile_pins() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_accounts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("test".to_owned(), "acc-pinned".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    let asks = host.availability_asks();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(
        asks[0]["requested_account_id"], "acc-pinned",
        "the probe asks about the pinned account, not any account: {asks:?}"
    );
    assert!(asks[0]["previous_account_id"].is_null(), "{asks:?}");
    assert!(asks[0]["excluded_account_id"].is_null(), "{asks:?}");
    assert_eq!(asks[0]["continuing"], false);
    assert_nothing_started(&host);
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
}

#[tokio::test]
async fn a_lift_whose_recheck_still_shows_spend_keeps_the_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let first = host.now_ms() + 1_800_000;
    host.set_availability_default(timed_quota(first));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], first);

    let later = host.now_ms() + 5_400_000;
    host.set_availability_default(timed_quota(later));
    crate::availability::on_limit_cleared(&state, &host).await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert!(
        turn_requests(&host).is_empty(),
        "a lift does not outrank spend the probe still reports"
    );
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "a lift that leaves spend spends nothing on a box"
    );
    assert_eq!(
        runtime_wait(&host, &root_id).await["retry_at_ms"],
        later,
        "the deadline follows the probe, never the event"
    );
    assert_eq!(availability_delay(&host), Some(5_400_000));

    host.set_availability_default(not_deferred());
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the owner's input survives the lift and the wait"
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

async fn fire_recheck(state: &RoomsState, host: &FakeHost, room_id: &str, session_id: &str) {
    let timer = host
        .availability_timers()
        .pop()
        .expect("the recheck timer is armed");
    assert!(timer.delay_ms <= 1_000, "{timer:?}");
    crate::availability::on_retry_timer(host, timer.payload.clone());
    wake::wake_session(state, host, room_id, session_id)
        .await
        .unwrap();
}

async fn set_session_profile(host: &FakeHost, room_id: &str, session_id: &str, profile: &str) {
    let mut tree = store::get_tree(host, room_id).await.unwrap().unwrap();
    tree.sessions.get_mut(session_id).unwrap().profile = profile.to_owned();
    store::put_tree(host, room_id, &tree).await.unwrap();
}

async fn clear_during_registration(
    host: &FakeHost,
    state: &RoomsState,
    gate: Arc<Barrier>,
) -> bool {
    let held = tokio::time::timeout(std::time::Duration::from_secs(2), gate.entered.notified())
        .await
        .is_ok();
    crate::availability::on_limit_cleared(state, host).await;
    gate.release.notify_one();
    held
}

async fn assert_requeued(host: &FakeHost, session_id: &str) {
    assert_eq!(
        host.availability_asks().len(),
        1,
        "one probe answers one recheck"
    );
    assert!(
        turn_requests(host).is_empty(),
        "nothing is spent as permission"
    );
    assert_eq!(
        runtime_wait(host, session_id).await,
        Value::Null,
        "no wait outlived the race"
    );
    assert_eq!(
        host.wakes.lock().unwrap_or_else(|e| e.into_inner()).len(),
        0,
        "no lift scan found a wait to wake"
    );
}

#[tokio::test]
async fn a_start_that_never_registered_arms_its_own_short_recheck() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    assert_eq!(
        runtime_wait(&host, &root_id).await,
        Value::Null,
        "no wake has run yet, so no lift can find a stored wait"
    );
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let gate = host.barrier("service.dyna_accounts.start_availability");
    let (woke, raced) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        clear_during_registration(&host, &state, gate)
    );
    assert!(raced, "the probe is held while the limit clears");
    woke.unwrap();
    assert_requeued(&host, &root_id).await;

    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "the requeued start arms one recheck");
    assert!(
        timers[0].delay_ms <= 1_000,
        "the recheck is short, not the next tick: {timers:?}"
    );
    assert_eq!(timers[0].payload["session_id"], root_id);

    crate::availability::on_retry_timer(&host, timers[0].payload.clone());
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(
        wakes
            .iter()
            .any(|(room, session)| room == &room_id && session == &root_id),
        "the armed recheck wakes the session that never registered: {wakes:?}"
    );

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the provider is still spent"
    );
    assert_eq!(
        runtime_wait(&host, &root_id).await["retry_at_ms"],
        retry_at,
        "the recheck registers the wait it could not write before"
    );
    assert_eq!(
        listed_deferred(&state, &host, &room_id).await["provider_id"],
        "mock",
        "the status row comes back with the registered wait"
    );
}

#[tokio::test]
async fn a_profile_change_during_the_probe_requeues_instead_of_claiming() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("blocked".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 600_000;
    host.set_availability_default(not_deferred());
    host.set_availability("other-provider", timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let looking_up = host.barrier("topic:dyna.profiles.lookup");
    let (woke, moved) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                looking_up.entered.notified(),
            )
            .await
            .is_ok();
            owner_call(
                &state,
                &host,
                "owner_set_profile",
                json!({ "room_id": &room_id, "session_id": &root_id, "profile": "blocked" }),
            )
            .await
            .unwrap();
            looking_up.release.notify_one();
            held
        }
    );

    assert!(moved, "the lookup is held while the profile moves under it");
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the answer for the route snapshotted before the move is not spent"
    );
    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "the moved route requeues: {timers:?}");
    assert!(timers[0].delay_ms <= 1_000, "{timers:?}");

    crate::availability::on_retry_timer(&host, timers[0].payload.clone());
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the new route is spent, so nothing starts"
    );
    assert_eq!(
        runtime_wait(&host, &root_id).await["provider_id"],
        "other-provider",
        "the recheck registers the wait for the route it now has"
    );
}

#[tokio::test]
async fn a_completed_pause_during_the_probe_claims_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(not_deferred());
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let probing = host.barrier("service.dyna_accounts.start_availability");
    let (woke, paused) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                probing.entered.notified(),
            )
            .await
            .is_ok();
            owner_call(
                &state,
                &host,
                "owner_set_paused",
                json!({ "room_id": &room_id, "paused": true }),
            )
            .await
            .unwrap();
            probing.release.notify_one();
            held
        }
    );

    assert!(paused, "the probe is held while the room pauses");
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "a start that meets a completed pause claims nothing"
    );
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    let runtime = load_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap()
        .value;
    assert!(runtime.active_turn.is_none());
    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    assert_eq!(
        feed_texts(&feed),
        vec!["go".to_owned()],
        "the input stays queued"
    );
}

#[tokio::test]
async fn a_completed_close_during_the_probe_claims_nothing() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let child = start_child(&state, &host, &room_id, "lead", &created.root_session.id).await;
    let child_id = child.session.id.clone();
    host.set_availability_default(not_deferred());
    owner_dm(&state, &host, &room_id, &child_id, "go").await;

    let probing = host.barrier("service.dyna_accounts.start_availability");
    let (woke, closed) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &child_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                probing.entered.notified(),
            )
            .await
            .is_ok();
            owner_call(
                &state,
                &host,
                "owner_close_session",
                json!({ "room_id": &room_id, "session_id": &child_id }),
            )
            .await
            .unwrap();
            probing.release.notify_one();
            held
        }
    );

    assert!(closed, "the probe is held while the session closes");
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "a start that meets a completed close claims nothing"
    );
    assert_eq!(runtime_wait(&host, &child_id).await, Value::Null);
    assert!(host.availability_timers().is_empty());
}

#[tokio::test]
async fn a_claimed_turn_dispatches_with_the_model_the_probe_carried() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("blocked".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let carried = crate::profile::resolve_profile(&host, "test")
        .await
        .unwrap();
    set_session_profile(&host, &room_id, &root_id, "blocked").await;
    queue_turn(&host, &root_id, 1, "done");

    let action = crate::turn_handoff::WakeAction::Start {
        turn_id: "turn-1".to_owned(),
        prompt: "go".to_owned(),
        direct_steers: Vec::new(),
        images: Vec::new(),
        attachments: Vec::new(),
        step_budget: None,
        provenance: None,
        model: Ok(Box::new(carried)),
    };
    let prepared = crate::turn_handoff::prepare_turn(&host, &root_id, action).await;
    prepared.run(&host, &root_id).await.unwrap();

    let requests = turn_requests(&host);
    assert_eq!(requests.len(), 1, "the claimed turn runs once");
    assert_eq!(
        requests[0].model_config.provider, "mock",
        "the turn uses the model the probe carried, not a new lookup"
    );
    assert_eq!(requests[0].model_config.model, "default");
}

#[tokio::test]
async fn a_failed_lookup_for_the_old_profile_does_not_reroute_to_the_new_one() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("blocked".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(not_deferred());
    set_session_profile(&host, &room_id, &root_id, "missing").await;
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let looking_up = host.barrier("topic:dyna.profiles.lookup");
    let (woke, moved) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                looking_up.entered.notified(),
            )
            .await
            .is_ok();
            set_session_profile(&host, &room_id, &root_id, "blocked").await;
            looking_up.release.notify_one();
            held
        }
    );

    assert!(moved, "the failing lookup is held while the profile moves");
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "a failed lookup for the old profile never starts the new one"
    );
    fire_recheck(&state, &host, &room_id, &root_id).await;
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the recheck asks about the profile the session now has"
    );
    let asks = host.availability_asks();
    assert_eq!(
        asks.last().map(|ask| ask["provider_id"].clone()),
        Some(json!("other-provider")),
        "the recheck probes the moved route: {asks:?}"
    );
}

#[tokio::test]
async fn a_profile_definition_change_wakes_a_deferred_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let later = host.now_ms() + 1_200_000;
    host.set_availability("mock", timed_quota(host.now_ms() + 3_600_000));
    host.set_availability("other-provider", timed_quota(later));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["provider_id"], "mock");
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("test".to_owned(), "other-provider".to_owned());
    crate::availability::on_profile_changed(&state, &host).await;

    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(
        wakes
            .iter()
            .any(|(room, session)| room == &room_id && session == &root_id),
        "the deferred session is woken when its profile changes: {wakes:?}"
    );

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the new route is still spent, so nothing starts"
    );
    assert_eq!(
        runtime_wait(&host, &root_id).await["provider_id"],
        "other-provider",
        "the recheck registers the wait for the route the profile now uses"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], later);
}

#[tokio::test]
async fn a_profile_edit_during_the_first_probe_keeps_no_obsolete_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability("mock", timed_quota(host.now_ms() + 3_600_000));
    host.set_availability("other-provider", not_deferred());
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let probing = host.barrier("service.dyna_accounts.start_availability");
    let (woke, edited) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                probing.entered.notified(),
            )
            .await
            .is_ok();
            host.profile_providers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert("test".to_owned(), "other-provider".to_owned());
            crate::availability::on_profile_changed(&state, &host).await;
            probing.release.notify_one();
            held
        }
    );

    assert!(
        edited,
        "the first probe is held while the profile is edited"
    );
    woke.unwrap();
    assert!(
        runtime_wait(&host, &root_id).await.is_null(),
        "the reply for the edited definition registers no wait"
    );
    assert!(
        turn_requests(&host).is_empty(),
        "a start stale against its profile edit dispatches nothing"
    );
    fire_recheck(&state, &host, &room_id, &root_id).await;
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the recheck starts on the edited definition"
    );
    let asks = host.availability_asks();
    assert_eq!(
        asks.last().map(|ask| ask["provider_id"].clone()),
        Some(json!("other-provider")),
        "the recheck probes the edited route: {asks:?}"
    );
}

#[tokio::test]
async fn a_profile_edit_during_the_first_probe_does_not_dispatch_the_old_route() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let later = host.now_ms() + 1_200_000;
    host.set_availability("mock", not_deferred());
    host.set_availability("other-provider", timed_quota(later));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let probing = host.barrier("service.dyna_accounts.start_availability");
    let (woke, edited) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                probing.entered.notified(),
            )
            .await
            .is_ok();
            host.profile_providers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert("test".to_owned(), "other-provider".to_owned());
            crate::availability::on_profile_changed(&state, &host).await;
            probing.release.notify_one();
            held
        }
    );

    assert!(
        edited,
        "the first probe is held while the profile is edited"
    );
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the ready reply for the edited definition starts nothing"
    );
    assert!(
        runtime_wait(&host, &root_id).await.is_null(),
        "no wait is stored for the route the start was probed on"
    );
    fire_recheck(&state, &host, &room_id, &root_id).await;
    assert!(
        turn_requests(&host).is_empty(),
        "the edited route is spent, so nothing starts"
    );
    assert_eq!(
        runtime_wait(&host, &root_id).await["provider_id"],
        "other-provider",
        "the recheck registers the wait for the edited route"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], later);
}

#[tokio::test]
async fn a_profile_edit_during_the_claim_save_applies_to_the_next_claim() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(not_deferred());
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    queue_turn(&host, &root_id, 1, "done");
    let saving = host.barrier_after("service.storage.kv_put", 2);
    let (woke, edited) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held =
                tokio::time::timeout(std::time::Duration::from_secs(2), saving.entered.notified())
                    .await
                    .is_ok();
            host.profile_providers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert("test".to_owned(), "other-provider".to_owned());
            crate::availability::on_profile_changed(&state, &host).await;
            saving.release.notify_one();
            held
        }
    );

    assert!(edited, "the claim save is held while the profile is edited");
    woke.unwrap();
    let requests = turn_requests(&host);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model_config.provider, "mock");
    assert!(requests[0].prompt.contains("go"));
    assert!(host.availability_timers().is_empty());
}

#[tokio::test]
async fn a_profile_edit_during_the_runtime_read_never_claims_the_route() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(not_deferred());
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let reading = host.barrier_after("service.storage.kv_get", 11);
    let (woke, edited) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                reading.entered.notified(),
            )
            .await
            .is_ok();
            host.profile_providers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert("test".to_owned(), "other-provider".to_owned());
            crate::availability::on_profile_changed(&state, &host).await;
            reading.release.notify_one();
            held
        }
    );

    assert!(
        edited,
        "the runtime read is held while the profile is edited"
    );
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "a start invalidated while it reads the runtime dispatches nothing"
    );
    let runtime = load_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap()
        .value;
    assert!(runtime.active_turn.is_none(), "no claim survives the edit");
    assert!(
        !host.availability_timers().is_empty(),
        "the start requeues for the edited definition"
    );
}

#[tokio::test]
async fn invalidating_prepared_job_input_leaves_the_hold_and_delivery_pending() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    let job = "background-job";
    host.add_resp_hold(sid, crate::resp::KIND_JOB, job, "Build");
    crate::seams::dispatch_inbox(
        &state,
        &host,
        dyna_session_contracts::METHOD_DELIVER,
        json!({
            "session_id": sid, "kind": "job", "text": "Build complete",
            "job_completion": {"id": job, "status": "finished"},
            "wake": true, "immediate": true,
        }),
    )
    .await
    .unwrap();
    let _ = load_session(&state, &host, room, sid).await.unwrap();
    host.set_availability_default(not_deferred());
    let feed = host.barrier_after("service.storage.log_read", 4);
    let (wake, invalidated) = tokio::join!(wake::wake_session(&state, &host, room, sid), async {
        let hit = tokio::time::timeout(std::time::Duration::from_secs(2), feed.entered.notified())
            .await
            .is_ok();
        crate::availability::on_profile_changed(&state, &host).await;
        feed.release.notify_one();
        hit
    });
    assert!(
        invalidated,
        "the prepared input read overlaps the profile edit"
    );
    wake.unwrap();
    assert_nothing_started(&host);
    let holds = crate::resp::list_holds(&host, sid).await.unwrap();
    assert!(holds.iter().any(|hold| hold.id == job));
    let runtime = load_session(&state, &host, room, sid).await.unwrap().value;
    assert!(runtime.active_turn.is_none());
    let [delivery] = runtime.open_deliveries.as_slice() else {
        panic!("the job completion should be the only delivery");
    };
    assert_eq!(delivery.state, DeliveryState::Pending);
    assert!(delivery.turn.is_none());
    assert!(availability_delay(&host).is_some());
}
