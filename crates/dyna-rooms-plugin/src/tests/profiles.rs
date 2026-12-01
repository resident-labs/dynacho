use nacho_contracts::llm::ModelConfig;

use super::*;
use crate::migrate::{self, Plan, plan};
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
async fn a_turn_runs_on_the_sessions_own_profile() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    run_one_turn(&state, &host, &created.room.id, &created.root_session.id).await;
    let resolved = host.profiles_calls_to("resolve");
    assert_eq!(resolved[0]["name"], "opus");
    assert!(host.profiles_calls_to("get_room_default").is_empty());
    let reqs = host.turn_reqs.lock().unwrap();
    assert_eq!(reqs[0].model_config.provider, "mock");
}

#[tokio::test]
async fn a_session_without_a_profile_runs_on_its_rooms_default() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    run_one_turn(&state, &host, &created.room.id, &created.root_session.id).await;
    assert_eq!(host.profiles_calls_to("resolve")[0]["name"], "test");
}

#[tokio::test]
async fn a_session_with_no_profile_to_run_on_fails_its_turn_without_a_model_call() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.no_room_default.lock().unwrap() = true;
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "go"}),
    )
    .await
    .unwrap();
    wake::wake_session(&state, &host, room_id, &created.root_session.id)
        .await
        .unwrap();
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(host.profiles_calls_to("resolve").is_empty());
}

#[tokio::test]
async fn a_session_started_without_a_profile_takes_its_callers_or_the_rooms_default() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = room_with_root_profile(&state, &host, "opus").await;
    let room_id = &created.room.id;
    let by_owner = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    assert_eq!(by_owner.session.profile, "test");
    let res = tool_call(
        &state,
        &host,
        &created.root_session.id,
        "session",
        json!({"action": "start", "name": "worker"}),
    )
    .await;
    assert!(res.ok, "{}", res.output);
    let started: StartSessionRes = serde_json::from_str(&res.output).unwrap();
    assert_eq!(started.session.profile, "opus");
    let typo = tool_call(
        &state,
        &host,
        &created.root_session.id,
        "session",
        json!({"action": "start", "name": "other", "profile": "missing"}),
    )
    .await;
    assert!(
        typo.summary.contains("profile_not_found"),
        "{}",
        typo.summary
    );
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
async fn every_profile_change_by_a_session_is_a_session_set_profile_request() {
    let state = RoomsState::new(RoomsConfig::default());
    let submitted: std::sync::Arc<Mutex<Vec<Value>>> = std::sync::Arc::default();
    let seen = submitted.clone();
    let host = FakeHost {
        ops_submit: Some(Box::new(move |input| {
            seen.lock().unwrap().push(input);
            Ok(json!({"operation": {"id": "op_1", "state": "pending"}}))
        })),
        ..FakeHost::default()
    };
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
    assert!(!res.ok);
    assert!(res.summary.contains("approval_pending"));
    let first_kind = submitted.lock().unwrap()[0]["kind"].clone();
    assert_eq!(first_kind, SET_PROFILE_KIND);
    assert_eq!(
        session_profile(&state, &host, &lead.session.id).await,
        "test"
    );
    let denied = tool_call(
        &state,
        &host,
        &lead.session.id,
        "session",
        json!({"action": "set_profile", "session": &created.root_session.id, "profile": "haiku"}),
    )
    .await;
    assert!(denied.summary.contains("forbidden"));
    let own = tool_call(
        &state,
        &host,
        &lead.session.id,
        "session",
        json!({"action": "set_profile", "session": &lead.session.id, "profile": "haiku"}),
    )
    .await;
    assert!(own.summary.contains("approval_pending"));
    let ops = submitted.lock().unwrap().clone();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[1]["actor"]["session"], json!(lead.session.id));
}

#[tokio::test]
async fn an_approval_that_ran_returns_its_result_without_writing_again() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost {
        ops_submit: Some(Box::new(|_| {
            Ok(
                json!({"operation": {"id": "op_2", "state": "done", "result": {
                    "output": {"session_id": "ses_lead", "profile": "haiku"}
                }}}),
            )
        })),
        ..FakeHost::default()
    };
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
    assert!(res.output.contains("ses_lead"));
    assert_eq!(
        session_profile(&state, &host, &lead.session.id).await,
        "test"
    );
}

#[tokio::test]
async fn an_approved_profile_change_is_applied() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let approved = |requested_by: &str| {
        json!({
            "op_id": "op_1",
            "kind": SET_PROFILE_KIND,
            "room_id": room_id,
            "actor": {"kind": "session", "session": &created.root_session.id},
            "args": {"room_id": room_id, "session_id": &lead.session.id, "profile": "haiku"},
            "requested_by": requested_by,
        })
    };
    let err = owner_call(&state, &host, "execute_approved", approved("dyna.ops"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    owner_call(
        &state,
        &host,
        "execute_approved",
        approved(crate::manifest::ID),
    )
    .await
    .unwrap();
    assert_eq!(
        session_profile(&state, &host, &lead.session.id).await,
        "haiku"
    );
    let mut missing = approved(crate::manifest::ID);
    missing["args"]["profile"] = json!("missing");
    let err = owner_call(&state, &host, "execute_approved", missing)
        .await
        .unwrap_err();
    assert_eq!(err.code, "profile_not_found");
    assert_eq!(
        session_profile(&state, &host, &lead.session.id).await,
        "haiku"
    );
}

fn model_config(provider: &str, model: &str, base_url: Option<&str>) -> ModelConfig {
    ModelConfig {
        provider: provider.to_owned(),
        model: model.to_owned(),
        base_url: base_url.map(str::to_owned),
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
    }
}

#[test]
fn the_migration_rule_prefers_accounts_then_a_stock_preset() {
    let presets = vec!["anthropic".to_owned(), "openrouter".to_owned()];
    let proxy = Some("http://127.0.0.1:7791/v1");
    assert_eq!(
        plan(
            &model_config("anthropic", "claude-haiku-4-5", proxy),
            &presets
        ),
        Plan::Accounts("anthropic")
    );
    assert_eq!(
        plan(&model_config("openai-compatible", "gpt-5", proxy), &presets),
        Plan::Accounts("openai")
    );
    assert_eq!(
        plan(&model_config("openrouter", "some/model", None), &presets),
        Plan::ApiKey("openrouter".to_owned())
    );
    assert!(matches!(
        plan(&model_config("openrouter", "some/model", proxy), &presets),
        Plan::Skip(_)
    ));
    assert!(matches!(
        plan(&model_config("mock", "default", None), &presets),
        Plan::Skip(_)
    ));
}

#[tokio::test]
async fn the_migration_runs_once_sets_the_host_default_and_leaves_sessions_on_it() {
    let config = RoomsConfig {
        model_config: Some(model_config(
            "anthropic",
            "claude-haiku-4-5",
            Some("http://127.0.0.1:7791/v1"),
        )),
        ..RoomsConfig::default()
    };
    let state = RoomsState::new(config);
    let host = FakeHost::default();
    *host.no_host_default.lock().unwrap() = true;
    let created = room_with_root_profile(&state, &host, "dyna-haiku").await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    migrate::run(&state, &host).await;
    let created_profiles = host.profiles_calls_to("create");
    assert_eq!(created_profiles.len(), 1);
    let profile = &created_profiles[0]["profile"];
    assert_eq!(profile["name"], migrate::MIGRATED_PROFILE);
    assert_eq!(profile["route"], "accounts");
    assert_eq!(profile["provider"], "anthropic");
    assert_eq!(profile["model"], "claude-haiku-4-5");
    assert!(profile.get("base_url").is_none());
    let host_defaults = host.profiles_calls_to("set_host_default");
    assert_eq!(
        host_defaults,
        vec![json!({"profile": migrate::MIGRATED_PROFILE})]
    );
    assert!(host.profiles_calls_to("set_room_default").is_empty());
    for id in [&created.root_session.id, &lead.session.id] {
        assert_eq!(session_profile(&state, &host, id).await, "");
    }
    migrate::run(&state, &host).await;
    assert_eq!(host.profiles_calls_to("create").len(), 1);
}

#[tokio::test]
async fn the_migration_keeps_a_host_default_already_set() {
    let config = RoomsConfig {
        model_config: Some(model_config("anthropic", "claude-haiku-4-5", None)),
        ..RoomsConfig::default()
    };
    let state = RoomsState::new(config);
    let host = FakeHost::default();
    setup_room(&state, &host).await;
    migrate::run(&state, &host).await;
    assert_eq!(host.profiles_calls_to("create").len(), 1);
    assert!(!host.profiles_calls_to("get_host_default").is_empty());
    assert!(host.profiles_calls_to("set_host_default").is_empty());
}

#[tokio::test]
async fn a_host_migrated_before_host_defaults_gets_default_as_its_host_default() {
    let config = RoomsConfig {
        model_config: Some(model_config("anthropic", "claude-haiku-4-5", None)),
        ..RoomsConfig::default()
    };
    let state = RoomsState::new(config);
    let host = FakeHost::default();
    *host.no_host_default.lock().unwrap() = true;
    crate::store::put_kv(&host, crate::store::NS_META, migrate::MIGRATED_KEY, &true)
        .await
        .unwrap();
    migrate::run(&state, &host).await;
    assert!(host.profiles_calls_to("create").is_empty());
    assert_eq!(
        host.profiles_calls_to("get"),
        vec![json!({"name": migrate::MIGRATED_PROFILE})]
    );
    assert_eq!(
        host.profiles_calls_to("set_host_default"),
        vec![json!({"profile": migrate::MIGRATED_PROFILE})]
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
