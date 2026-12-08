use dyna_accounts_contracts::ACCOUNTS_SERVICE;
use dyna_room::api::SessionDeferred;

use super::*;

pub(super) fn managed_host() -> FakeHost {
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap()
        .insert("test".into(), PROFILES_SERVICE.into());
    host.profile_api_bindings.lock().unwrap().insert(
        "test".into(),
        ApiProfileBinding {
            provider_id: "quota-api".into(),
            model: "managed-model".into(),
            reasoning_effort: None,
            codemode_only: false,
        },
    );
    let provider = decode(json!({
        "id": "quota-api", "name": "API", "icon": "", "service": "service.fixture",
        "capabilities": ["quota_handoff"]
    }))
    .unwrap();
    host.account_providers.lock().unwrap().push(provider);
    host
}

pub(super) fn wait(host: &FakeHost, retry_at_ms: Option<i64>) {
    *host.availability.lock().unwrap() = Some(Ok(StartAvailability::Wait { provider_name: "API".into(), retry_at_ms }));
}

pub(super) async fn stored_wait(host: &FakeHost, room: &str, sid: &str) -> Option<SessionDeferred> {
    store::get_kv(
        host,
        &format!("dyna_rooms_work_{room}"),
        &format!("quota_wait/{sid}"),
    )
    .await
    .unwrap()
}

async fn dm(state: &RoomsState, host: &FakeHost, room: &str, sid: &str, text: &str) {
    owner_call(
        state,
        host,
        "owner_dm",
        json!({"room_id": room, "session_id": sid, "text": text}),
    )
    .await
    .unwrap();
}

fn take_wakes(host: &FakeHost) -> Vec<(String, String)> {
    std::mem::take(&mut *host.wakes.lock().unwrap())
}

async fn job_held(host: &FakeHost, sid: &str, job: &str) -> bool {
    crate::resp::list_holds(host, sid)
        .await
        .unwrap()
        .iter()
        .any(|h| h.kind == crate::resp::KIND_JOB && h.id == job)
}

async fn assert_pending(state: &RoomsState, host: &FakeHost, room: &str, sid: &str, count: usize) {
    let rt = load_session(state, host, room, sid).await.unwrap().value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.open_deliveries.len(), count);
    assert!(
        rt.open_deliveries
            .iter()
            .all(|d| d.state == DeliveryState::Pending && d.turn.is_none() && d.wake)
    );
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(host.sandbox_ensures.lock().unwrap().is_empty());
    assert!(!host.has_marked(&format!("emit:{TOPIC_SESSION_TURN_SETTLED}")));
}

async fn race_probe(
    state: &RoomsState,
    host: &FakeHost,
    room: &str,
    sid: &str,
    change: impl Future<Output = ()>,
) {
    let probe = host.barrier(&format!("{ACCOUNTS_SERVICE}.{START_AVAILABILITY}"));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let (wake, ()) = tokio::join!(wake::wake_session(state, host, room, sid), async {
            probe.entered.notified().await;
            change.await;
            probe.release.notify_one();
        });
        wake.unwrap();
    })
    .await
    .expect("the lifecycle change must complete while the availability request is outstanding");
}

#[tokio::test]
async fn a_profile_change_during_admission_keeps_the_job_pending_and_held() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = managed_host();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    let job = "compile";
    host.add_resp_hold(sid, crate::resp::KIND_JOB, job, "build");
    crate::seams::dispatch_inbox(
        &state,
        &host,
        dyna_session_contracts::METHOD_DELIVER,
        json!({"session_id": sid, "kind": "job", "text": "build done", "job_completion": {"id": job, "status": "finished"}, "wake": true, "immediate": true}),
    )
    .await
    .unwrap();
    wait(&host, None);
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    let deferred = stored_wait(&host, room, sid).await.unwrap();
    assert_eq!(deferred.provider_id, "quota-api");
    assert_eq!(deferred.retry_at_ms, None);
    assert_pending(&state, &host, room, sid, 1).await;
    assert!(job_held(&host, sid, job).await);

    *host.availability.lock().unwrap() = None;
    take_wakes(&host);
    race_probe(&state, &host, room, sid, async {
        owner_call(
            &state,
            &host,
            "owner_set_profile",
            json!({"room_id": room, "session_id": sid, "profile": "other"}),
        )
        .await
        .unwrap();
        assert!(stored_wait(&host, room, sid).await.is_none());
    })
    .await;
    assert_pending(&state, &host, room, sid, 1).await;
    assert!(job_held(&host, sid, job).await);
    assert!(take_wakes(&host).contains(&(room.clone(), sid.clone())));
}

#[tokio::test]
async fn a_pause_during_the_first_probe_does_not_register_a_stale_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = managed_host();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    dm(&state, &host, room, sid, "go").await;
    wait(&host, None);
    race_probe(&state, &host, room, sid, async {
        owner_call(
            &state,
            &host,
            "owner_set_paused",
            json!({"room_id": room, "paused": true}),
        )
        .await
        .unwrap();
    })
    .await;
    assert_pending(&state, &host, room, sid, 1).await;
    assert!(stored_wait(&host, room, sid).await.is_none());
}

#[tokio::test]
async fn new_input_wakes_a_waiting_session_without_waiting_for_the_tick() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = managed_host();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    wait(&host, Some(host.now_ms() + 60_000));
    dm(&state, &host, room, sid, "first").await;
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    take_wakes(&host);
    dm(&state, &host, room, sid, "second").await;
    assert_eq!(take_wakes(&host), [(room.clone(), sid.clone())]);
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_eq!(host.availability_requests.lock().unwrap().len(), 2);
    assert_pending(&state, &host, room, sid, 2).await;
}

#[tokio::test]
async fn startup_rechecks_the_wait_and_pending_recovery_does_not_double_wake_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = managed_host();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    dm(&state, &host, room, sid, "go").await;
    wait(&host, None);
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    drop(state);
    let state = RoomsState::new(RoomsConfig::default());
    take_wakes(&host);
    host.availability_requests.lock().unwrap().clear();
    let future = Some(host.now_ms() + 90_000);
    wait(&host, future);
    wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(host.availability_requests.lock().unwrap().len(), 1);
    assert_eq!(
        stored_wait(&host, room, sid).await.unwrap().retry_at_ms,
        future
    );
    assert!(take_wakes(&host).is_empty());

    wake::on_tick(&state, &host).await;
    assert_eq!(host.availability_requests.lock().unwrap().len(), 2);
    assert!(take_wakes(&host).is_empty());
    *host.availability.lock().unwrap() = None;
    wake::on_tick(&state, &host).await;
    assert_eq!(host.availability_requests.lock().unwrap().len(), 3);
    assert_eq!(take_wakes(&host), [(room.clone(), sid.clone())]);
    assert_pending(&state, &host, room, sid, 1).await;
}

#[tokio::test]
async fn a_failed_wait_list_falls_back_to_normal_admission_but_pause_skips_the_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = managed_host();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    dm(&state, &host, room, sid, "go").await;
    wait(&host, None);
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    let original = stored_wait(&host, room, sid).await.unwrap();
    take_wakes(&host);
    *host.fail_queue_list.lock().unwrap() =
        Some((format!("dyna_rooms_work_{room}"), "quota_wait/".into()));
    wake::on_tick(&state, &host).await;
    assert_eq!(stored_wait(&host, room, sid).await.unwrap(), original);
    assert_eq!(take_wakes(&host), [(room.clone(), sid.clone())]);
    assert_eq!(host.availability_requests.lock().unwrap().len(), 1);
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_eq!(host.availability_requests.lock().unwrap().len(), 2);
    assert_eq!(stored_wait(&host, room, sid).await.unwrap(), original);
    assert_pending(&state, &host, room, sid, 1).await;

    *host.fail_queue_list.lock().unwrap() = None;
    *host.availability.lock().unwrap() = None;
    link_call(
        &state,
        &host,
        "set_session_paused",
        json!({"room_id": room, "session_id": sid, "paused": true}),
    )
    .await
    .unwrap();
    wake::on_tick(&state, &host).await;
    assert_eq!(stored_wait(&host, room, sid).await.unwrap(), original);
    assert!(take_wakes(&host).is_empty());
    assert_eq!(host.availability_requests.lock().unwrap().len(), 2);
    assert_pending(&state, &host, room, sid, 1).await;
}

#[tokio::test]
async fn both_work_queue_passes_leave_sessions_without_keys_untouched() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = managed_host();
    let created = setup_room(&state, &host).await;
    let (room, waiter) = (&created.room.id, &created.root_session.id);
    let other = start_child(&state, &host, room, "other", waiter)
        .await
        .session
        .id;
    dm(&state, &host, room, waiter, "defer me").await;
    wait(&host, None);
    wake::wake_session(&state, &host, room, waiter)
        .await
        .unwrap();
    dm(&state, &host, room, &other, "pending but not waiting").await;
    let namespace = format!("dyna_rooms_work_{room}");
    host.add_resp_hold(&other, crate::resp::KIND_JOB, "running", "build");
    host.add_resp_hold(waiter, crate::resp::KIND_JOB, "finished", "build");
    {
        let mut rt = load_session(&state, &host, room, waiter).await.unwrap();
        rt.value.pending_job_releases.push("finished".into());
        rt.save(&host).await.unwrap();
    }
    store::put_kv(
        &host,
        &namespace,
        &format!("release_pending/{waiter}/finished"),
        &true,
    )
    .await
    .unwrap();
    take_wakes(&host);
    host.availability_requests.lock().unwrap().clear();
    let tree = store::get_tree(&host, room).await.unwrap().unwrap();
    host.timeline.lock().unwrap().clear();

    crate::quota_wait::recheck_room(&state, &host, &created.room, &tree)
        .await
        .unwrap();
    crate::job_release::retry_pending(&state, &host, room).await;

    let trace = host.marks();
    for prefix in ["quota_wait/", "release_pending/"] {
        assert!(
            trace.contains(&format!("kv_list:{namespace}/{prefix}")),
            "{trace:?}"
        );
    }
    assert!(!trace.iter().any(|op| op.contains(&other)), "{trace:?}");
    let asked: Vec<_> = host
        .availability_requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.session_id.clone())
        .collect();
    assert_eq!(asked.as_slice(), std::slice::from_ref(waiter));
    assert!(!job_held(&host, waiter, "finished").await);
    assert!(take_wakes(&host).is_empty());
    assert!(job_held(&host, &other, "running").await);
}

#[tokio::test]
async fn an_unavailable_admission_service_does_not_block_a_managed_start() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = managed_host();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    dm(&state, &host, room, sid, "keep working").await;
    *host.availability.lock().unwrap() = Some(Err(HostError::new("unavailable", "lookup failed")));
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "done".into(),
        },
    }));
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    let requests = host.availability_requests.lock().unwrap().clone();
    let [asked] = requests.as_slice() else {
        panic!("expected one admission request: {requests:?}")
    };
    assert_eq!(asked.provider_id, "quota-api");
    assert_eq!(asked.model, "managed-model");
    assert_eq!(asked.session_id, *sid);
    let turns = host.turn_reqs.lock().unwrap().clone();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].prompt.contains("keep working"));
    assert_eq!(turns[0].model_config.provider, PROFILES_SERVICE);
    assert!(stored_wait(&host, room, sid).await.is_none());
    let settled: Vec<_> = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
        .map(|(_, event)| event["outcome"].clone())
        .collect();
    assert_eq!(settled, [json!("completed")]);
}
