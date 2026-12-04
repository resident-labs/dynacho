use dyna_room::types::TurnOutcome;

use super::*;
use crate::profile::SET_PROFILE_KIND;
use crate::wake::SettleRequest;

fn with_agent_cli_profile(host: &FakeHost, name: &str) {
    host.profile_runtimes
        .lock()
        .unwrap()
        .insert(name.to_owned(), "agent-cli".to_owned());
    let provider = decode(json!({
        "id":"mock", "name":"mock", "icon":"", "service":"service.mock.cli", "runtime_id":"agent-cli"
    })).unwrap();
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
async fn start_session_binds_agent_cli_runtime_from_profile() {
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
        NewSession { room_id, parent, name: "cli", profile: "neon", box_host: "box-1" },
    )
    .await;
    let pod = start_with_profile(
        &state,
        &host,
        NewSession { room_id, parent, name: "pod", profile: "test", box_host: "box-1" },
    )
    .await;

    let bound = host.thread_runtimes.lock().unwrap().clone();
    let sandboxes = host.thread_sandboxes.lock().unwrap().clone();
    assert!(bound.contains(&(cli.session.id.clone(), "local".to_owned())));
    assert!(bound.contains(&(pod.session.id.clone(), "local".to_owned())));
    assert!(sandboxes.contains(&(cli.session.id, "podman".to_owned())));
    assert!(sandboxes.contains(&(pod.session.id, "podman".to_owned())));
}

#[tokio::test]
async fn set_profile_rebinds_between_agent_cli_podman_and_local() {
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
        NewSession { room_id, parent, name: "boxed", profile: "neon", box_host: "box-1" },
    )
    .await;
    let local = start_with_profile(
        &state,
        &host,
        NewSession { room_id, parent, name: "local", profile: "neon", box_host: "local" },
    )
    .await;
    host.thread_runtimes.lock().unwrap().clear();
    host.thread_sandboxes.lock().unwrap().clear();

    apply_profile(&state, &host, (room_id, parent, &boxed.session.id), "test").await;
    apply_profile(&state, &host, (room_id, parent, &local.session.id), "test").await;

    let rebound = host.thread_runtimes.lock().unwrap().clone();
    let sandboxes = host.thread_sandboxes.lock().unwrap().clone();
    assert_eq!(
        rebound,
        vec![
            (boxed.session.id.clone(), "local".to_owned()),
            (local.session.id.clone(), "local".to_owned()),
        ]
    );
    assert_eq!(
        sandboxes,
        vec![
            (boxed.session.id, "podman".to_owned()),
            (local.session.id, "local".to_owned()),
        ]
    );
}

#[tokio::test]
async fn mid_turn_steer_session_routes_only_runtime_profiles_and_handles_queued_one() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "neon");
    set_steer_reply(&host, Ok(json!({ "queued": 1 })));
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let parent = &created.root_session.id;

    let cli = start_with_profile(
        &state,
        &host,
        NewSession { room_id, parent, name: "cli", profile: "neon", box_host: "" },
    )
    .await;
    let loop_sess = start_with_profile(
        &state,
        &host,
        NewSession { room_id, parent, name: "loop", profile: "test", box_host: "" },
    )
    .await;
    set_active_turn(&state, &host, room_id, &cli.session.id, "turn_cli").await;
    admit_cli(&host, &cli.session.id, "turn_cli").await;
    set_active_turn(&state, &host, room_id, &loop_sess.session.id, "turn_loop").await;

    assert!(steer_call(&state, &host, room_id, &loop_sess.session.id, "stay on pre_model").await.queued);
    assert!(host.runtime_steers.lock().unwrap().is_empty());

    assert!(steer_call(&state, &host, room_id, &cli.session.id, "pivot now").await.queued);
    let steers = host.runtime_steers.lock().unwrap().clone();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["session_id"], cli.session.id);
    assert_eq!(steers[0]["content"], "pivot now");
    assert_eq!(steers[0]["visible"], true);
    let cli_rt = load_session(&state, &host, room_id, &cli.session.id).await.unwrap().value;
    assert!(cli_rt.queued_steers.is_empty());
    assert!(cli_rt.open_deliveries.is_empty());
}

#[tokio::test]
async fn mid_turn_steer_session_with_queued_zero_stays_pending_and_wakes_on_settle() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "neon");
    set_steer_reply(&host, Ok(json!({ "queued": 0 })));
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let cli = start_with_profile(
        &state,
        &host,
        NewSession { room_id, parent: &created.root_session.id, name: "cli", profile: "neon", box_host: "" },
    )
    .await;
    set_active_turn(&state, &host, room_id, &cli.session.id, "turn_cli").await;
    admit_cli(&host, &cli.session.id, "turn_cli").await;
    host.wakes.lock().unwrap().clear();

    assert!(steer_call(&state, &host, room_id, &cli.session.id, "next turn").await.queued);
    let rt = load_session(&state, &host, room_id, &cli.session.id).await.unwrap().value;
    assert_eq!(rt.queued_steers[0].prompt, "next turn");
    assert!(rt.open_deliveries.is_empty());

    let req = SettleRequest {
        room_id: room_id.clone(),
        session_id: cli.session.id.clone(),
        turn_id: "turn_cli".to_owned(),
        outcome: TurnOutcome::Completed,
        cause: dyna_room::types::TurnCause::None,
        final_text: "done".to_owned(),
        error: String::new(),
    };
    wake::settle_active_turn(&state, &host, req).await.unwrap();
    assert!(host.wakes.lock().unwrap().iter().any(|(_, sid)| sid == &cli.session.id));
}

#[tokio::test]
async fn late_input_stays_in_rooms_while_only_the_previous_cli_turn_is_admitted() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "neon");
    let created: CreateRoomRes = decode(owner_call(
        &state, &host, "create_room", json!({"name":"cli", "root_profile":"neon"}),
    ).await.unwrap()).unwrap();
    let (room_id, sid) = (&created.room.id, &created.root_session.id);
    admit_cli(&host, sid, "previous").await;
    set_active_turn(&state, &host, room_id, sid, "claimed").await;
    set_steer_reply(&host, Ok(json!({"queued":1})));

    owner_call(&state, &host, "owner_dm", json!({
        "room_id":room_id, "session_id":sid, "text":"late DM",
    })).await.unwrap();
    steer_call(&state, &host, room_id, sid, "private instructions").await;

    assert!(host.runtime_steers.lock().unwrap().is_empty());
    let rt = load_session(&state, &host, room_id, sid).await.unwrap().value;
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Pending);
    assert!(rt.open_deliveries[0].turn.is_none());
    assert_eq!(rt.queued_steers[0].prompt, "private instructions");
}

#[tokio::test]
async fn mid_turn_dm_marks_delivery_taken_on_queued_one_and_pending_on_queued_zero() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "neon");
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let spec = NewSession {
        room_id,
        parent: &created.root_session.id,
        name: "cli",
        profile: "neon",
        box_host: "",
    };
    let cli = start_with_profile(&state, &host, spec).await;
    set_active_turn(&state, &host, room_id, &cli.session.id, "turn_cli").await;
    admit_cli(&host, &cli.session.id, "turn_cli").await;

    set_steer_reply(&host, Ok(json!({ "queued": 1 })));
    let dm1 = json!({ "room_id": room_id, "session_id": &cli.session.id, "text": "accepted" });
    owner_call(&state, &host, "owner_dm", dm1).await.unwrap();

    set_steer_reply(&host, Ok(json!({ "queued": 0 })));
    let dm2 = json!({ "room_id": room_id, "session_id": &cli.session.id, "text": "deferred" });
    owner_call(&state, &host, "owner_dm", dm2).await.unwrap();

    let steers = host.runtime_steers.lock().unwrap().clone();
    assert!(steers[0]["content"].as_str().unwrap().starts_with("[Dyna]"));
    assert!(steers[0]["content"].as_str().unwrap().contains("accepted"));
    let rt = load_session(&state, &host, room_id, &cli.session.id).await.unwrap().value;
    assert_eq!(rt.open_deliveries.len(), 2);
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Taken);
    assert_eq!(rt.open_deliveries[0].turn.as_deref(), Some("turn_cli"));
    assert!(rt.open_deliveries[0].steered);
    assert_eq!(rt.open_deliveries[1].state, DeliveryState::Pending);
    assert!(rt.open_deliveries[1].wake);

    let settle = SettleRequest {
        room_id: room_id.clone(),
        session_id: cli.session.id.clone(),
        turn_id: "turn_cli".to_owned(),
        outcome: TurnOutcome::Completed,
        cause: dyna_room::types::TurnCause::None,
        final_text: "first turn done".to_owned(),
        error: String::new(),
    };
    wake::settle_active_turn(&state, &host, settle).await.unwrap();
    host.turn_reqs.lock().unwrap().clear();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: cli.session.id.clone(),
        turn_id: 2,
        step: 1,
        phase: LoopPhase::Completed { answer: "handled".to_owned() },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, room_id, &cli.session.id).await.unwrap();
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].prompt.contains("deferred"));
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
async fn empty_host_defaults_to_remote_runtime_while_explicit_local_stays_unboxed() {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("podman".to_owned()),
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "default-box", "root_profile": "test" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let room_id = &created.room.id;
    let parent = &created.root_session.id;

    let default_child = start_with_profile(
        &state,
        &host,
        NewSession { room_id, parent, name: "worker", profile: "test", box_host: "" },
    )
    .await;
    let local_child = start_with_profile(
        &state,
        &host,
        NewSession { room_id, parent, name: "unboxed", profile: "test", box_host: "local" },
    )
    .await;

    let bound = host.thread_runtimes.lock().unwrap().clone();
    let sandboxes = host.thread_sandboxes.lock().unwrap().clone();
    assert!(bound.contains(&(created.root_session.id.clone(), "local".to_owned())));
    assert!(bound.contains(&(default_child.session.id.clone(), "local".to_owned())));
    assert!(bound.contains(&(local_child.session.id.clone(), "local".to_owned())));
    assert!(sandboxes.contains(&(created.root_session.id, "podman".to_owned())));
    assert!(sandboxes.contains(&(default_child.session.id, "podman".to_owned())));
    assert!(sandboxes.contains(&(local_child.session.id, "local".to_owned())));
}

#[tokio::test]
async fn room_and_session_runtime_overrides_and_setters_follow_precedence() {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("podman".to_owned()),
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    let create_in = json!({ "name": "rt-room", "root_profile": "test", "runtime": "cloudflare" });
    let created: CreateRoomRes = decode(owner_call(&state, &host, "create_room", create_in).await.unwrap()).unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    assert_eq!(created.room.runtime.as_deref(), Some("cloudflare"));

    let child_in = json!({
        "room_id": room_id, "name": "boat-worker", "parent": root_id, "profile": "test", "runtime": "boat"
    });
    let child: StartSessionRes = decode(owner_call(&state, &host, "owner_start_session", child_in).await.unwrap()).unwrap();
    assert_eq!(child.session.runtime.as_deref(), Some("boat"));

    let bound = host.thread_runtimes.lock().unwrap().clone();
    let sandboxes = host.thread_sandboxes.lock().unwrap().clone();
    assert!(bound.contains(&(root_id.clone(), "local".to_owned())));
    assert!(bound.contains(&(child.session.id.clone(), "local".to_owned())));
    assert!(sandboxes.contains(&(root_id.clone(), "cloudflare".to_owned())));
    assert!(sandboxes.contains(&(child.session.id.clone(), "boat".to_owned())));

    let set_room = json!({ "room_id": room_id, "runtime": "sandbox-router" });
    let updated_room: crate::models::RoomMeta = decode(owner_call(&state, &host, "set_room_runtime", set_room).await.unwrap()).unwrap();
    assert_eq!(updated_room.runtime.as_deref(), Some("sandbox-router"));

    let clear_sess = json!({ "room_id": room_id, "session_id": &child.session.id, "runtime": null });
    let cleared: crate::models::SessionRecord = decode(owner_call(&state, &host, "owner_set_session_runtime", clear_sess).await.unwrap()).unwrap();
    assert_eq!(cleared.runtime, None);
    assert_eq!(
        host.thread_runtimes.lock().unwrap().last(),
        Some(&(child.session.id.clone(), "local".to_owned()))
    );
    assert_eq!(
        host.thread_sandboxes.lock().unwrap().last(),
        Some(&(child.session.id.clone(), "sandbox-router".to_owned()))
    );
}

#[tokio::test]
async fn service_backed_profile_binds_local_loop_and_honest_sandbox_runtime() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    with_agent_cli_profile(&host, "haiku");
    host.profile_providers
        .lock()
        .unwrap()
        .insert("astra".to_owned(), "service.test_model_provider".to_owned());

    let create_in = json!({ "name": "demo", "root_profile": "haiku", "runtime": "sandbox-router" });
    let created: CreateRoomRes =
        decode(owner_call(&state, &host, "create_room", create_in).await.unwrap()).unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    assert_eq!(host.thread_runtimes.lock().unwrap().last(), Some(&(root_id.clone(), "local".to_owned())));
    assert_eq!(host.thread_sandboxes.lock().unwrap().last(), Some(&(root_id.clone(), "sandbox-router".to_owned())));

    host.thread_runtimes.lock().unwrap().clear();
    host.thread_sandboxes.lock().unwrap().clear();
    let set_astra = json!({ "room_id": room_id, "session_id": root_id, "profile": "astra" });
    owner_call(&state, &host, "owner_set_profile", set_astra).await.unwrap();
    assert_eq!(host.thread_runtimes.lock().unwrap().as_slice(), &[(root_id.clone(), "local".to_owned())]);
    assert_eq!(host.thread_sandboxes.lock().unwrap().as_slice(), &[(root_id.clone(), "sandbox-router".to_owned())]);

    host.thread_runtimes.lock().unwrap().clear();
    host.thread_sandboxes.lock().unwrap().clear();
    let set_cf = json!({ "room_id": room_id, "session_id": root_id, "runtime": "cloudflare" });
    let updated: crate::models::SessionRecord =
        decode(owner_call(&state, &host, "owner_set_session_runtime", set_cf).await.unwrap()).unwrap();
    assert_eq!(updated.runtime.as_deref(), Some("cloudflare"));
    assert_eq!(host.thread_runtimes.lock().unwrap().as_slice(), &[(root_id.clone(), "local".to_owned())]);
    assert_eq!(host.thread_sandboxes.lock().unwrap().as_slice(), &[(root_id.clone(), "cloudflare".to_owned())]);

    host.thread_runtimes.lock().unwrap().clear();
    host.thread_sandboxes.lock().unwrap().clear();
    let set_haiku = json!({ "room_id": room_id, "session_id": root_id, "profile": "haiku" });
    owner_call(&state, &host, "owner_set_profile", set_haiku).await.unwrap();
    assert_eq!(host.thread_runtimes.lock().unwrap().as_slice(), &[(root_id.clone(), "local".to_owned())]);
    assert_eq!(host.thread_sandboxes.lock().unwrap().as_slice(), &[(root_id.clone(), "cloudflare".to_owned())]);
}

#[tokio::test]
async fn wake_rebinds_local_loop_and_sandbox_before_run_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap()
        .insert("astra".to_owned(), "service.test_model_provider".to_owned());

    let create_in = json!({
        "name": "demo",
        "root_profile": "astra",
        "runtime": "sandbox-router",
    });
    let created: CreateRoomRes =
        decode(owner_call(&state, &host, "create_room", create_in).await.unwrap()).unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    host.thread_runtimes.lock().unwrap().clear();
    host.thread_sandboxes.lock().unwrap().clear();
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
        host.thread_sandboxes.lock().unwrap().as_slice(),
        &[(root_id.clone(), "sandbox-router".to_owned())]
    );
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].model_config.provider, "service.test_model_provider");
}
