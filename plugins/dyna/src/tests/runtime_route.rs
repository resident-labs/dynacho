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
async fn local_loop_uses_native_compute_while_cloudflare_loop_never_allocates_native_pin() {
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
    assert_eq!(host.sandbox_ensures.lock().unwrap().len(), 1);
    assert!(host.native_compute_pins.lock().unwrap().contains_key(&local_room.root_session.id));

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
    assert_eq!(host.sandbox_ensures.lock().unwrap().len(), 1);
    assert!(!host.native_compute_pins.lock().unwrap().contains_key(cf_root_id));
    assert_eq!(host.turn_reqs.lock().unwrap().len(), 2);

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
async fn registry_default_and_room_change_reconcile_inheriting_sessions_only() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.default_runtime_id.lock().unwrap() = Some("cloudflare".to_owned());

    let created: CreateRoomRes = decode(
        owner_call(&state, &host, "create_room", json!({ "name": "default-cf", "root_profile": "test" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    assert_eq!(host.effective_runtime_id(root_id), "cloudflare");

    let explicit_local: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": room_id, "name": "pinned-local", "parent": root_id, "profile": "test", "runtime": "local" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let inheriting: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": room_id, "name": "inheriting", "parent": root_id, "profile": "test" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(host.effective_runtime_id(&explicit_local.session.id), "local");
    assert_eq!(host.effective_runtime_id(&inheriting.session.id), "cloudflare");

    for next in ["local", "cloudflare"] {
        owner_call(&state, &host, "set_room_runtime", json!({ "room_id": room_id, "runtime": next }))
            .await
            .unwrap();
        assert_eq!(host.effective_runtime_id(root_id), next);
        assert_eq!(host.effective_runtime_id(&inheriting.session.id), next);
        assert_eq!(host.effective_runtime_id(&explicit_local.session.id), "local");
    }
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
    assert_eq!(compute_err.code, "unknown_provider");
}
