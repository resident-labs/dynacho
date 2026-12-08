use super::*;
use crate::profile::SET_PROFILE_KIND;

fn completed(session_id: &str) -> TurnRes {
    TurnRes {
        session_id: session_id.to_owned(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "done".to_owned(),
        },
        steps_executed: 1,
    }
}

async fn run_one_turn(state: &RoomsState, host: &FakeHost, room_id: &str, session_id: &str) {
    let _ = owner_call(
        state,
        host,
        "owner_post",
        json!({"room_id": room_id, "text": "go"}),
    )
    .await
    .unwrap();
    host.turn_results
        .lock()
        .unwrap()
        .push_back(Ok(completed(session_id)));
    wake::wake_session(state, host, room_id, session_id)
        .await
        .unwrap();
}

async fn room_with_root_profile(
    state: &RoomsState,
    host: &FakeHost,
    profile: &str,
) -> CreateRoomRes {
    decode(
        owner_call(
            state,
            host,
            "create_room",
            json!({"name": "dyna", "root_profile": profile}),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

async fn session_profile(state: &RoomsState, host: &FakeHost, session_id: &str) -> String {
    let record = owner_call(
        state,
        host,
        "get_session",
        json!({"session_id": session_id}),
    )
    .await
    .unwrap();
    record["profile"].as_str().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn a_model_config_only_profile_runs_without_calling_accounts() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    quota_deferral::wait(&host, None);
    host.timeline.lock().unwrap().clear();
    run_one_turn(&state, &host, &created.room.id, &created.root_session.id).await;
    assert!(!host.marks().iter().any(|call| call.starts_with("accounts:")));
    let resolved = host.profiles_calls_to("resolve");
    assert_eq!(resolved[0]["name"], "opus");
    let reqs = host.turn_reqs.lock().unwrap();
    assert_eq!(reqs[0].model_config.provider, "mock");
}

#[tokio::test]
async fn a_turn_for_a_session_with_an_empty_profile_fails_without_a_model_call() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    let room_id = &created.room.id;
    let mut tree = store::get_tree(&host, room_id).await.unwrap().unwrap();
    tree.sessions
        .get_mut(&created.root_session.id)
        .unwrap()
        .profile
        .clear();
    store::put_kv(&host, store::NS_TREE, &store::room_key(room_id), &tree)
        .await
        .unwrap();
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "go"}),
    )
    .await
    .unwrap();
    let before_wake = host.profiles_calls_to("resolve").len();
    wake::wake_session(&state, &host, room_id, &created.root_session.id)
        .await
        .unwrap();
    let events = host.events.lock().unwrap().clone();
    let (_, settled) = events
        .iter()
        .find(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
        .unwrap();
    assert_eq!(settled["outcome"], "failed");
    let error = settled["error"].as_str().unwrap();
    assert!(
        error.contains("has no profile; set one with the session tool's set_profile"),
        "{error}"
    );
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert_eq!(host.profiles_calls_to("resolve").len(), before_wake);
}

#[tokio::test]
async fn a_session_started_without_a_profile_is_refused_for_the_owner_and_for_a_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    let room_id = &created.room.id;
    let gets = host.profiles_calls_to("get").len();
    let req = json!({"room_id": room_id, "name": "lead", "parent": &created.root_session.id});
    let by_owner = owner_call(&state, &host, "owner_start_session", req.clone())
        .await
        .unwrap_err();
    assert_eq!(by_owner.code, "invalid_args");
    assert_eq!(by_owner.message, "name and profile are required");
    let by_link = link_call(&state, &host, "start_session", req)
        .await
        .unwrap_err();
    assert_eq!(by_link.code, "invalid_args");
    let res = tool_call(
        &state,
        &host,
        &created.root_session.id,
        "session",
        json!({"action": "start", "name": "worker"}),
    )
    .await;
    assert!(!res.ok);
    assert!(res.summary.contains("invalid_args"), "{}", res.summary);
    assert!(res.output.contains("name and profile are required"));
    assert_eq!(host.profiles_calls_to("get").len(), gets);
    let tree = store::get_tree(&host, room_id).await.unwrap().unwrap();
    assert_eq!(tree.sessions.len(), 1);
}

#[tokio::test]
async fn create_room_refuses_an_empty_root_profile() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    for req in [
        json!({"name": "dyna"}),
        json!({"name": "dyna", "root_profile": "  "}),
    ] {
        let err = owner_call(&state, &host, "create_room", req)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_args");
        assert_eq!(err.message, "room name and root profile are required");
    }
    assert!(host.profiles_calls_to("get").is_empty());
    assert!(crate::store::get_room_ids(&host).await.unwrap().is_empty());
}

#[tokio::test]
async fn get_session_returns_the_record_with_room_and_profile_at_the_top() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    let record = owner_call(
        &state,
        &host,
        "get_session",
        json!({"session_id": &created.root_session.id}),
    )
    .await
    .unwrap();
    assert_eq!(record["room_id"], json!(created.room.id));
    assert_eq!(record["profile"], "opus");
    let err = owner_call(
        &state,
        &host,
        "get_session",
        json!({"session_id": "ses_nope"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "not_found");
}

#[tokio::test]
async fn every_profile_change_by_a_session_is_classified_as_session_set_profile() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;

    let payload = nacho_kernel::Payload::json(&json!({
        "room_id": room_id,
        "session_id": &created.root_session.id,
        "tool_name": "session",
        "arguments": {"action": "set_profile", "session": "lead", "profile": "haiku"},
    }))
    .unwrap();
    let outcome = crate::ops_policy::classify(&state, &host, payload)
        .await
        .unwrap();
    let nacho_kernel::InterceptOutcome::Halt(halted) = outcome else {
        panic!("expected Halt for set_profile");
    };
    let decision: Value = halted.parse_json().unwrap();
    assert_eq!(decision["decision"]["gate"]["kind"], SET_PROFILE_KIND);
    assert_eq!(
        session_profile(&state, &host, &lead.session.id).await,
        "test"
    );

    let denied_payload = nacho_kernel::Payload::json(&json!({
        "room_id": room_id,
        "session_id": &lead.session.id,
        "tool_name": "session",
        "arguments": {"action": "set_profile", "session": &created.root_session.id, "profile": "haiku"},
    }))
    .unwrap();
    let denied = crate::ops_policy::classify(&state, &host, denied_payload)
        .await
        .unwrap();
    let nacho_kernel::InterceptOutcome::Halt(denied_halted) = denied else {
        panic!("expected Halt refuse for forbidden set_profile");
    };
    let denied_json: Value = denied_halted.parse_json().unwrap();
    assert_eq!(denied_json["decision"]["refuse"]["code"], "forbidden");

    let own_payload = nacho_kernel::Payload::json(&json!({
        "room_id": room_id,
        "session_id": &lead.session.id,
        "tool_name": "session",
        "arguments": {"action": "set_profile", "session": &lead.session.id, "profile": "haiku"},
    }))
    .unwrap();
    let own = crate::ops_policy::classify(&state, &host, own_payload)
        .await
        .unwrap();
    let nacho_kernel::InterceptOutcome::Halt(own_halted) = own else {
        panic!("expected Halt gate for own set_profile");
    };
    let own_json: Value = own_halted.parse_json().unwrap();
    assert_eq!(own_json["decision"]["gate"]["kind"], SET_PROFILE_KIND);
}

#[tokio::test]
async fn direct_set_profile_tool_applies_and_validates_profile() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;

    let res = tool_call(
        &state,
        &host,
        &created.root_session.id,
        "session",
        json!({"action": "set_profile", "session": "lead", "profile": "haiku"}),
    )
    .await;
    assert!(res.ok, "{}", res.output);
    assert_eq!(
        session_profile(&state, &host, &lead.session.id).await,
        "haiku"
    );

    let missing = tool_call(
        &state,
        &host,
        &created.root_session.id,
        "session",
        json!({"action": "set_profile", "session": "lead", "profile": "missing"}),
    )
    .await;
    assert!(!missing.ok);
    assert!(missing.summary.contains("profile_not_found"));
    assert_eq!(
        session_profile(&state, &host, &lead.session.id).await,
        "haiku"
    );
}

#[tokio::test]
async fn a_room_whose_root_profile_does_not_exist_is_refused() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let err = owner_call(
        &state,
        &host,
        "create_room",
        json!({"name": "dyna", "root_profile": "missing"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "profile_not_found");
    assert!(crate::store::get_room_ids(&host).await.unwrap().is_empty());
    let created = room_with_root_profile(&state, &host, "opus").await;
    assert_eq!(created.root_session.profile, "opus");
}

#[tokio::test]
async fn owner_set_profile_updates_turn_model() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    let lead = start_child(&state, &host, &created.room.id, "lead", &created.root_session.id).await;

    let res = owner_call(
        &state,
        &host,
        "owner_set_profile",
        json!({"room_id": &created.room.id, "session_id": &lead.session.id, "profile": "haiku"}),
    )
    .await
    .unwrap();
    assert_eq!(res["session_id"], json!(lead.session.id));
    assert_eq!(res["profile"], "haiku");
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": &created.room.id, "session_id": &lead.session.id, "text": "go"}),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(completed(&lead.session.id)));
    wake::wake_session(&state, &host, &created.room.id, &lead.session.id)
        .await
        .unwrap();
    let resolved = host.profiles_calls_to("resolve");
    assert_eq!(resolved.last().unwrap()["name"], "haiku");
}

#[tokio::test]
async fn owner_set_profile_refuses_unknown_profile_other_room_and_closed_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    let other: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({"name": "other", "root_profile": "opus"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let lead = start_child(&state, &host, &created.room.id, "lead", &created.root_session.id).await;

    let bad = owner_call(
        &state,
        &host,
        "owner_set_profile",
        json!({"room_id": &created.room.id, "session_id": &lead.session.id, "profile": "missing"}),
    )
    .await
    .unwrap_err();
    assert_eq!(bad.code, "profile_not_found");

    let wrong_room = owner_call(
        &state,
        &host,
        "owner_set_profile",
        json!({"room_id": &other.room.id, "session_id": &lead.session.id, "profile": "opus"}),
    )
    .await
    .unwrap_err();
    assert_eq!(wrong_room.code, "not_found");

    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": &created.room.id, "session_id": &lead.session.id}),
    )
    .await
    .unwrap();
    let closed = owner_call(
        &state,
        &host,
        "owner_set_profile",
        json!({"room_id": &created.room.id, "session_id": &lead.session.id, "profile": "opus"}),
    )
    .await
    .unwrap_err();
    assert_eq!(closed.code, "session_closed");
}
