use super::*;

fn queue_completed_turn(host: &FakeHost, sid: &str) {
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.to_owned(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "ok".to_owned(),
        },
        steps_executed: 1,
    }));
}

async fn post_and_run_turn(state: &RoomsState, host: &FakeHost, room_id: &str, sid: &str, text: &str) {
    owner_call(state, host, "owner_post", json!({ "room_id": room_id, "text": text }))
        .await
        .unwrap();
    queue_completed_turn(host, sid);
    wake::wake_session(state, host, room_id, sid).await.unwrap();
}

#[tokio::test]
async fn rooms_never_pre_places_compute_on_local_or_cloudflare_wake() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();

    let local_room: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "local-loop", "root_profile": "test", "runtime": "local" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    post_and_run_turn(&state, &host, &local_room.room.id, &local_room.root_session.id, "hi local").await;
    assert!(host.sandbox_ensures.lock().unwrap().is_empty());
    assert!(host.native_compute_pins.lock().unwrap().is_empty());

    let cf_room: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "cf-loop", "root_profile": "test", "runtime": "cloudflare" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (cf_room_id, cf_root_id) = (&cf_room.room.id, &cf_room.root_session.id);
    post_and_run_turn(&state, &host, cf_room_id, cf_root_id, "hi cloudflare").await;
    assert!(host.sandbox_ensures.lock().unwrap().is_empty());
    assert!(!host.native_compute_pins.lock().unwrap().contains_key(cf_root_id));
    assert_eq!(host.turn_reqs.lock().unwrap().len(), 2);
    assert_eq!(
        *host.turn_expected_runtimes.lock().unwrap(),
        vec![Some("local".to_owned()), Some("cloudflare".to_owned())]
    );

    host.native_compute_pins
        .lock()
        .unwrap()
        .insert(cf_root_id.clone(), "cf-container".to_owned());
    post_and_run_turn(&state, &host, cf_room_id, cf_root_id, "with stale pin").await;
    let feed = store::read_feed(&host, cf_room_id, 0, None).await.unwrap();
    assert!(
        feed.iter()
            .any(|ev| ev.post.text.contains("cloudflare loop cannot run with a native compute pin"))
    );
}

#[tokio::test]
async fn global_and_room_default_changes_only_affect_new_sessions() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(&state, &host, "create_room", json!({ "name": "policy", "root_profile": "test" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    assert_eq!(host.effective_runtime_id(root_id), "local");

    *host.default_runtime_id.lock().unwrap() = Some("cloudflare".to_owned());
    assert_eq!(host.effective_runtime_id(root_id), "local");

    let pinned_local: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": room_id, "name": "pinned", "parent": root_id, "profile": "test", "runtime": "local" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let rejecting = RejectingSettingsHost {
        inner: &host,
        mode: RejectionMode::RejectRuntimeAndCompute,
    };
    api::dispatch(
        &state,
        &rejecting,
        CallMeta { service: SERVICE, method: "set_room_runtime" },
        json!({ "room_id": room_id, "runtime": "cloudflare" }),
    )
    .await
    .unwrap();
    assert_eq!(host.effective_runtime_id(root_id), "local");
    assert_eq!(host.effective_runtime_id(&pinned_local.session.id), "local");

    let next_child: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": room_id, "name": "new-child", "parent": root_id, "profile": "test" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(host.effective_runtime_id(&next_child.session.id), "cloudflare");
}

#[tokio::test]
async fn close_delegates_to_runtimes_unpin_compute_and_surfaces_failure() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "cf-close", "root_profile": "test", "runtime": "cloudflare" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let worker_a = start_child(&state, &host, room_id, "worker-a", root_id).await;
    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": worker_a.session.id }),
    )
    .await
    .unwrap();
    assert!(host.compute_clears.lock().unwrap().is_empty());
    assert!(host.cf_compute_clears.lock().unwrap().is_empty());
    assert_eq!(
        *host.unpin_compute_calls.lock().unwrap(),
        vec![worker_a.session.id.clone()]
    );
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(!feed.iter().any(|ev| ev.post.text.contains("could not release their sandboxes")));

    let worker_b = start_child(&state, &host, room_id, "worker-b", root_id).await;
    *host.unpin_compute_error.lock().unwrap() = Some("do unreachable".to_owned());
    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": worker_b.session.id }),
    )
    .await
    .unwrap();
    assert!(host.compute_clears.lock().unwrap().is_empty());
    assert!(host.cf_compute_clears.lock().unwrap().is_empty());
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(feed.iter().any(|ev| {
        ev.post.text.contains("could not release their sandboxes")
            && ev.post.text.contains(&worker_b.session.id)
    }));
}

#[tokio::test]
async fn missing_runtimes_authority_fails_closed_without_native_pin() {
    let state = RoomsState::new(RoomsConfig::default());
    let base = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &base,
            "create_room",
            json!({ "name": "cf-absent", "root_profile": "test", "runtime": "cloudflare" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    owner_call(&state, &base, "owner_post", json!({ "room_id": room_id, "text": "hello" }))
        .await
        .unwrap();
    let absent_host = RejectingSettingsHost {
        inner: &base,
        mode: RejectionMode::RuntimesAbsent,
    };
    wake::wake_session(&state, &absent_host, room_id, root_id)
        .await
        .unwrap();
    assert!(base.sandbox_ensures.lock().unwrap().is_empty());
    assert!(base.native_compute_pins.lock().unwrap().is_empty());
    assert!(base.turn_reqs.lock().unwrap().is_empty());
    let feed = store::read_feed(&base, room_id, 0, None).await.unwrap();
    assert!(
        feed.iter()
            .any(|ev| ev.post.text.contains("service.runtimes is unavailable"))
    );
}

#[tokio::test]
async fn creation_validation_fails_before_binding_runtime() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "id": "room_dup", "name": "dup", "root_profile": "test" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let _child: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": room_id, "name": "worker", "parent": root_id, "profile": "test" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let bound_before = host.thread_runtimes.lock().unwrap().len();

    assert!(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "id": "room_dup", "name": "dup2", "root_profile": "test" }),
        )
        .await
        .is_err()
    );
    assert!(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": room_id, "name": "bad-parent", "parent": "missing", "profile": "test" }),
        )
        .await
        .is_err()
    );
    assert!(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": room_id, "name": "worker", "parent": root_id, "profile": "test" }),
        )
        .await
        .is_err()
    );
    assert_eq!(host.thread_runtimes.lock().unwrap().len(), bound_before);
}

#[derive(Clone, Copy)]
enum RejectionMode {
    RuntimesAbsent,
    RejectRuntimeAndCompute,
}

struct RejectingSettingsHost<'a> {
    inner: &'a FakeHost,
    mode: RejectionMode,
}

impl Host for RejectingSettingsHost<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match (self.mode, service, method) {
                (RejectionMode::RuntimesAbsent, services::RUNTIMES, _) => Err(HostError::new(
                    "service_not_found",
                    "service.runtimes not mounted",
                )),
                (RejectionMode::RejectRuntimeAndCompute, services::RUNTIMES, "set_thread_runtime") => {
                    Err(HostError::new("runtime_switch_refused", "switch guard refused"))
                }
                (RejectionMode::RejectRuntimeAndCompute, services::COMPUTE, "set_session_compute") => {
                    Err(HostError::new("unknown_provider", "compute provider is not registered"))
                }
                _ => self.inner.call(service, method, input).await,
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit_intercept(topic, data)
    }
}

#[tokio::test]
async fn bind_before_publish_leaves_rooms_trees_briefs_and_holds_untouched_on_failure() {
    let state = RoomsState::new(RoomsConfig::default());
    let base = FakeHost::default();
    let absent_host = RejectingSettingsHost {
        inner: &base,
        mode: RejectionMode::RuntimesAbsent,
    };

    let err = api::dispatch(
        &state,
        &absent_host,
        CallMeta { service: SERVICE, method: "create_room" },
        json!({ "id": "room_uncreated", "name": "cf", "root_profile": "test", "runtime": "cloudflare" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "runtime_unavailable");
    assert!(store::get_room_ids(&base).await.unwrap().is_empty());
    assert!(store::get_stored_tree(&base, "room_uncreated").await.unwrap().is_none());

    let created = setup_room(&state, &base).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let rejecting_host = RejectingSettingsHost {
        inner: &base,
        mode: RejectionMode::RejectRuntimeAndCompute,
    };
    let start_err = api::dispatch(
        &state,
        &rejecting_host,
        CallMeta { service: SERVICE, method: "owner_start_session" },
        json!({
            "room_id": room_id, "name": "never-created", "parent": root_id,
            "profile": "test", "runtime": "cloudflare", "brief": "do work"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(start_err.code, "runtime_switch_refused");
    let tree = store::get_tree(&base, room_id).await.unwrap().unwrap();
    assert_eq!(tree.sessions.len(), 1);
    assert!(store::read_feed(&base, room_id, 0, None).await.unwrap().is_empty());
    assert!(base.resp_holds.lock().unwrap().get(root_id).is_none());
}

#[tokio::test]
async fn rejected_runtime_or_compute_override_surfaces_error_and_does_not_persist() {
    let state = RoomsState::new(RoomsConfig::default());
    let base = FakeHost::default();
    let created = setup_room(&state, &base).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    let host = RejectingSettingsHost {
        inner: &base,
        mode: RejectionMode::RejectRuntimeAndCompute,
    };
    let rt_err = api::dispatch(
        &state,
        &host,
        CallMeta { service: SERVICE, method: "owner_set_session_runtime" },
        json!({ "room_id": room_id, "session_id": root_id, "runtime": "bogus" }),
    )
    .await
    .unwrap_err();
    assert_eq!(rt_err.code, "unknown_runtime");
    let tree = store::get_tree(&base, room_id).await.unwrap().unwrap();
    assert_eq!(tree.sessions[root_id].runtime, None);

    let compute_err = api::dispatch(
        &state,
        &host,
        CallMeta { service: SERVICE, method: "owner_set_session_compute" },
        json!({ "room_id": room_id, "session_id": root_id, "provider_id": "cloudflare" }),
    )
    .await
    .unwrap_err();
    assert_eq!(compute_err.code, "unknown_method");
    assert!(base.session_computes.lock().unwrap().is_empty());
}
