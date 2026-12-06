use super::*;
use crate::profile::SET_PROFILE_KIND;

fn with_agent_cli_profile(host: &FakeHost, name: &str) {
    host.profile_runtimes
        .lock()
        .unwrap()
        .insert(name.to_owned(), "agent-cli".to_owned());
    let provider = decode(json!({
        "id":"mock", "name":"mock", "icon":"", "service":"service.mock.cli", "runtime_id":"agent-cli"
    }))
    .unwrap();
    host.account_providers.lock().unwrap().push(provider);
}

async fn admit_cli(host: &FakeHost, session_id: &str, turn_id: &str) {
    use crate::handoff_state::{self, AdmittedTurn, BoundModel, Delivery};
    handoff_state::save(
        host,
        session_id,
        &AdmittedTurn {
            binding: BoundModel {
                provider: "mock".into(),
                model: "default".into(),
                account: "mock-account".into(),
                reasoning: None,
                runtime: Some("agent-cli".into()),
            },
            room_turn_id: turn_id.into(),
            loop_turn_id: 1,
            route_provider: "mock".into(),
            route_model: "default".into(),
            acp_direct_tool: None,
            delivery: Delivery::Pending,
            had_prefix: false,
        },
    )
    .await
    .unwrap();
}

fn set_steer_reply(host: &FakeHost, reply: Result<Value, HostError>) {
    *host.runtime_steer_reply.lock().unwrap() = Some(reply);
}

struct NewSession<'a> {
    room_id: &'a str,
    parent: &'a str,
    name: &'a str,
    profile: &'a str,
    box_host: &'a str,
}

async fn start_with_profile(
    state: &RoomsState,
    host: &FakeHost,
    spec: NewSession<'_>,
) -> StartSessionRes {
    decode(
        owner_call(
            state,
            host,
            "owner_start_session",
            json!({
                "room_id": spec.room_id,
                "name": spec.name,
                "parent": spec.parent,
                "profile": spec.profile,
                "host": spec.box_host,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

async fn apply_profile(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str, &str),
    profile: &str,
) {
    let (room_id, actor_id, session_id) = ids;
    owner_call(
        state,
        host,
        "execute_approved",
        json!({
            "op_id": "op_profile",
            "kind": SET_PROFILE_KIND,
            "room_id": room_id,
            "actor": { "kind": "session", "session": actor_id },
            "args": { "room_id": room_id, "session_id": session_id, "profile": profile },
            "requested_by": crate::manifest::ID,
        }),
    )
    .await
    .unwrap();
}

async fn steer_call(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    text: &str,
) -> SteerSessionRes {
    decode(
        link_call(
            state,
            host,
            "steer_session",
            json!({ "room_id": room_id, "session_id": session_id, "text": text }),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn start_session_binds_local_turn_runtime_and_compute_provider() {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("podman".to_owned()),
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "neon");
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let parent = &created.root_session.id;

    let cli = start_with_profile(
        &state,
        &host,
        NewSession {
            room_id,
            parent,
            name: "cli",
            profile: "neon",
            box_host: "box-1",
        },
    )
    .await;
    let pod = start_with_profile(
        &state,
        &host,
        NewSession {
            room_id,
            parent,
            name: "pod",
            profile: "test",
            box_host: "box-1",
        },
    )
    .await;

    let bound = host.thread_runtimes.lock().unwrap().clone();
    let computes = host.session_computes.lock().unwrap().clone();
    assert!(bound.contains(&(cli.session.id.clone(), "local".to_owned())));
    assert!(bound.contains(&(pod.session.id.clone(), "local".to_owned())));
    assert!(computes.contains(&(cli.session.id, Some("podman".to_owned()))));
    assert!(computes.contains(&(pod.session.id, Some("podman".to_owned()))));
}

#[tokio::test]
async fn host_local_does_not_opt_out_of_compute() {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("podman".to_owned()),
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "neon");
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let parent = &created.root_session.id;

    let boxed = start_with_profile(
        &state,
        &host,
        NewSession {
            room_id,
            parent,
            name: "boxed",
            profile: "neon",
            box_host: "box-1",
        },
    )
    .await;
    let local_host = start_with_profile(
        &state,
        &host,
        NewSession {
            room_id,
            parent,
            name: "local-host",
            profile: "neon",
            box_host: "local",
        },
    )
    .await;
    host.thread_runtimes.lock().unwrap().clear();
    host.session_computes.lock().unwrap().clear();

    apply_profile(&state, &host, (room_id, parent, &boxed.session.id), "test").await;
    apply_profile(
        &state,
        &host,
        (room_id, parent, &local_host.session.id),
        "test",
    )
    .await;

    let rebound = host.thread_runtimes.lock().unwrap().clone();
    let computes = host.session_computes.lock().unwrap().clone();
    assert_eq!(
        rebound,
        vec![
            (boxed.session.id.clone(), "local".to_owned()),
            (local_host.session.id.clone(), "local".to_owned()),
        ]
    );
    assert_eq!(
        computes,
        vec![
            (boxed.session.id, Some("podman".to_owned())),
            (local_host.session.id, Some("podman".to_owned())),
        ]
    );
}

#[tokio::test]
async fn late_input_stays_in_rooms_during_admission_and_during_a_live_cli_turn() {
    for admitted_turn in ["previous", "live"] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        with_agent_cli_profile(&host, "neon");
        let created: CreateRoomRes = decode(
            owner_call(
                &state,
                &host,
                "create_room",
                json!({"name":"cli", "root_profile":"neon"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let (room_id, sid) = (&created.room.id, &created.root_session.id);
        admit_cli(&host, sid, admitted_turn).await;
        set_active_turn(&state, &host, room_id, sid, "live").await;
        set_steer_reply(&host, Ok(json!({"queued":1})));

        owner_call(
            &state,
            &host,
            "owner_dm",
            json!({
                "room_id":room_id, "session_id":sid, "text":"late DM",
            }),
        )
        .await
        .unwrap();
        steer_call(&state, &host, room_id, sid, "private instructions").await;

        assert!(host.runtime_steers.lock().unwrap().is_empty());
        if admitted_turn == "live" {
            let payload = pre_model_payload(sid.clone(), 1, 1, Vec::new());
            let pre = pre_model::on_pre_model_local(&state, &host, payload)
                .await
                .unwrap();
            assert!(pre.messages.iter().all(|message| !message.visible));
        }
        let rt = load_session(&state, &host, room_id, sid)
            .await
            .unwrap()
            .value;
        assert_eq!(rt.open_deliveries[0].state, DeliveryState::Pending);
        assert!(rt.open_deliveries[0].turn.is_none());
        assert_eq!(rt.queued_steers[0].prompt, "private instructions");
    }
}

#[tokio::test]
async fn create_room_binds_agent_cli_runtime_for_root_profile() {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("podman".to_owned()),
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "neon");
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "agy-room", "root_profile": "neon" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let bound = host.thread_runtimes.lock().unwrap().clone();
    assert!(bound.contains(&(created.root_session.id, "local".to_owned())));
}

#[tokio::test]
async fn runtime_local_is_stripped_and_never_bound_as_compute() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "no-local", "root_profile": "test", "runtime": "local" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(created.room.runtime, None);
    let computes = host.session_computes.lock().unwrap().clone();
    assert_eq!(computes, vec![(created.root_session.id, None)]);
}

#[tokio::test]
async fn room_and_session_compute_overrides_and_setters_follow_precedence() {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("podman".to_owned()),
        ..RoomsConfig::default()
    });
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
        "room_id": room_id, "name": "boat-worker", "parent": root_id, "profile": "test", "runtime": "boat"
    });
    let child: StartSessionRes = decode(
        owner_call(&state, &host, "owner_start_session", child_in)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(child.session.runtime.as_deref(), Some("boat"));

    let bound = host.thread_runtimes.lock().unwrap().clone();
    let computes = host.session_computes.lock().unwrap().clone();
    assert!(bound.contains(&(root_id.clone(), "local".to_owned())));
    assert!(bound.contains(&(child.session.id.clone(), "local".to_owned())));
    assert!(computes.contains(&(root_id.clone(), Some("cloudflare".to_owned()))));
    assert!(computes.contains(&(child.session.id.clone(), Some("boat".to_owned()))));

    let set_room = json!({ "room_id": room_id, "runtime": "cf-container" });
    let updated_room: crate::models::RoomMeta = decode(
        owner_call(&state, &host, "set_room_runtime", set_room)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(updated_room.runtime.as_deref(), Some("cf-container"));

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
        Some(&(child.session.id.clone(), "local".to_owned()))
    );
    assert_eq!(
        host.session_computes.lock().unwrap().last(),
        Some(&(child.session.id.clone(), Some("cf-container".to_owned())))
    );
}

#[tokio::test]
async fn wake_rebinds_local_loop_and_compute_before_run_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap()
        .insert("astra".to_owned(), "service.test_model_provider".to_owned());

    let create_in = json!({
        "name": "demo",
        "root_profile": "astra",
        "runtime": "cf-container",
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

    assert_eq!(
        host.thread_runtimes.lock().unwrap().as_slice(),
        &[(root_id.clone(), "local".to_owned())]
    );
    assert_eq!(
        host.session_computes.lock().unwrap().as_slice(),
        &[(root_id.clone(), Some("cf-container".to_owned()))]
    );
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].model_config.provider, "service.test_model_provider");
}
