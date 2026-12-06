use super::*;

#[tokio::test]
async fn room_and_session_runtime_bind_loop_runtime_without_touching_compute() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let create_in = json!({ "name": "rt-room", "root_profile": "test", "runtime": "cloudflare" });
    let created: CreateRoomRes = decode(
        owner_call(&state, &host, "create_room", create_in)
            .await
            .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    assert_eq!(created.room.runtime.as_deref(), Some("cloudflare"));

    let child_in = json!({
        "room_id": room_id, "name": "worker", "parent": root_id, "profile": "test", "runtime": "local"
    });
    let child: StartSessionRes = decode(
        owner_call(&state, &host, "owner_start_session", child_in)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(child.session.runtime.as_deref(), Some("local"));

    let bound = host.thread_runtimes.lock().unwrap().clone();
    assert!(bound.contains(&(root_id.clone(), "cloudflare".to_owned())));
    assert!(bound.contains(&(child.session.id.clone(), "local".to_owned())));
    assert!(host.session_computes.lock().unwrap().is_empty());

    let clear_sess = json!({ "room_id": room_id, "session_id": &child.session.id, "runtime": null });
    let cleared: crate::models::SessionRecord = decode(
        owner_call(&state, &host, "owner_set_session_runtime", clear_sess)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cleared.runtime, None);
    assert_eq!(
        host.thread_runtimes.lock().unwrap().last(),
        Some(&(child.session.id.clone(), "cloudflare".to_owned()))
    );
    assert!(host.session_computes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wake_uses_compute_pool_without_submitting_runtime_or_compute_overrides() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap()
        .insert("astra".to_owned(), "service.test_model_provider".to_owned());

    let create_in = json!({
        "name": "demo",
        "root_profile": "astra",
        "runtime": "cloudflare",
    });
    let created: CreateRoomRes = decode(
        owner_call(&state, &host, "create_room", create_in)
            .await
            .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    host.thread_runtimes.lock().unwrap().clear();
    host.session_computes.lock().unwrap().clear();
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": room_id, "text": "hello astra" }),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: root_id.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "ok".to_owned(),
        },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();

    assert!(host.thread_runtimes.lock().unwrap().is_empty());
    assert!(host.session_computes.lock().unwrap().is_empty());
    assert_eq!(host.sandbox_ensures.lock().unwrap().len(), 1);
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].model_config.provider, "service.test_model_provider");
}

struct RejectingSettingsHost<'a> {
    inner: &'a FakeHost,
    reject_runtime: bool,
    reject_compute: bool,
}

impl Host for RejectingSettingsHost<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match (service, method) {
                (services::RUNTIMES, "set_thread_runtime") if self.reject_runtime => Err(
                    HostError::new("unknown_runtime", "runtime is not registered"),
                ),
                (services::COMPUTE, "set_session_compute") if self.reject_compute => Err(
                    HostError::new("unknown_provider", "compute provider is not registered"),
                ),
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
async fn rejected_runtime_or_compute_override_surfaces_error_and_does_not_persist() {
    let state = RoomsState::new(RoomsConfig::default());
    let base = FakeHost::default();
    let created = setup_room(&state, &base).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    let host = RejectingSettingsHost {
        inner: &base,
        reject_runtime: true,
        reject_compute: true,
    };
    let rt_err = api::dispatch(
        &state,
        &host,
        CallMeta {
            service: SERVICE,
            method: "owner_set_session_runtime",
        },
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
        CallMeta {
            service: SERVICE,
            method: "owner_set_session_compute",
        },
        json!({ "room_id": room_id, "session_id": root_id, "provider_id": "cloudflare" }),
    )
    .await
    .unwrap_err();
    assert_eq!(compute_err.code, "unknown_provider");
}
