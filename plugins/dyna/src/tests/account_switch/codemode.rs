use dyna_accounts_contracts::AccountSwitchEvent;

use super::*;
use crate::handoff_state::{self, AdmittedTurn};
use crate::turn_handoff::{WakeAction, prepare_turn};

const FIRST_TURN: &str = "failed-api-turn";
const INPUT: &str = "Work until the account runs out.";

#[tokio::test]
async fn account_continuation_stages_the_edited_codemode_preference_on_a_new_turn() {
    let (state, host, created) = codemode_switch_fixture().await;
    let (room, sid) = (created.room.id, created.root_session.id);

    let first = failed_api_turn(&state, &host, (&room, &sid)).await;
    account_switch::on_account_switch(
        &state,
        &host,
        AccountSwitchEvent {
            session_id: sid.clone(),
            provider_id: "codex".into(),
            from_account_id: "acc-a".into(),
            loop_turn_id: Some(first.loop_turn_id),
        },
    )
    .await
    .unwrap();
    host.wakes.lock().unwrap().clear();
    wake::wake_session(&state, &host, &room, &sid)
        .await
        .unwrap();
    assert_eq!(*host.wakes.lock().unwrap(), [(room.clone(), sid.clone())]);
    assert!(host.events.lock().unwrap().iter().any(|(topic, event)| {
        topic == TOPIC_SESSION_TURN_SETTLED
            && event["turn_id"] == FIRST_TURN
            && event["continuation_committed"] == true
    }));
    assert_eq!(
        account_switch::source(&host, &sid).await.unwrap(),
        Some(account_switch::Continuation::AccountChange {
            provider: "codex".into(),
            from: "acc-a".into()
        })
    );
    assert_eq!(host.profiles_calls_to(METHOD_STAGE_API_TURN).len(), 1);

    host.profile_api_bindings
        .lock()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .codemode_only = true;
    *host.selected_account.lock().unwrap() = Some("acc-b".into());
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: first.loop_turn_id + 1,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "Continued on account B.".into(),
        },
    }));
    wake::wake_session(&state, &host, &room, &sid)
        .await
        .unwrap();
    assert_re_admitted(&host, &sid, &first).await;
}

async fn codemode_switch_fixture() -> (RoomsState, FakeHost, CreateRoomRes) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = switch_test_room(&state, &host).await;
    *host.account_providers.lock().unwrap() = serde_json::from_value(json!([{
        "id": "codex", "name": "Codex fixture", "icon": "", "service": "service.mock.api",
        "capabilities": ["quota_handoff"]
    }]))
    .unwrap();
    host.profile_providers
        .lock()
        .unwrap()
        .insert("test".into(), PROFILES_SERVICE.into());
    host.profile_api_bindings.lock().unwrap().insert(
        "test".into(),
        ApiProfileBinding {
            provider_id: "codex".into(),
            model: "mock".into(),
            reasoning_effort: None,
            codemode_only: false,
        },
    );
    *host.sandbox_instance_id.lock().unwrap() = Some("fixture-box".into());
    *host.selected_account.lock().unwrap() = Some("acc-a".into());
    *host.codemode_admission_tool.lock().unwrap() = Some("code_exec".into());
    (state, host, created)
}

async fn failed_api_turn(
    state: &RoomsState,
    host: &FakeHost,
    (room, sid): (&str, &str),
) -> AdmittedTurn {
    post_dm(state, host, (room, sid), INPUT).await;
    claim_pending_as_orphan(state, host, room, sid, FIRST_TURN).await;
    let phase = LoopPhase::Failed {
        error: "quota".into(),
    };
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.into(),
        turn_id: 1,
        step: 1,
        steps_executed: 1,
        phase: phase.clone(),
    }));
    let prepared = prepare_turn(
        host,
        sid,
        WakeAction::Start {
            turn_id: FIRST_TURN.into(),
            prompt: INPUT.into(),
            direct_steers: Vec::new(),
            images: Vec::new(),
            attachments: Vec::new(),
            step_budget: None,
            provenance: None,
            model: Ok(Box::new(
                crate::profile::resolve_profile(host, "test").await.unwrap(),
            )),
        },
    )
    .await;
    assert!(!prepared.deferred_pre_dispatch);
    let result = prepared.run(host, sid).await;
    assert!(matches!(result.unwrap().phase, LoopPhase::Failed { .. }));
    let first = handoff_state::read(host, sid).await.unwrap().unwrap();
    let config = host.turn_reqs.lock().unwrap()[0].model_config.clone();
    *host.handoff_checkpoint.lock().unwrap() = Some(
        serde_json::from_value(json!({
            "session_id": sid, "turn_id": first.loop_turn_id, "step": 1, "max_steps": 32,
            "phase": phase, "model_config": config, "messages": [{"role": "user", "content": INPUT}]
        }))
        .unwrap(),
    );
    first
}

async fn assert_re_admitted(host: &FakeHost, sid: &str, first: &AdmittedTurn) {
    let next = handoff_state::read(host, sid).await.unwrap().unwrap();
    assert_eq!(first.room_turn_id, FIRST_TURN);
    assert_ne!(first.room_turn_id, next.room_turn_id);
    assert_ne!(first.route_model, next.route_model);
    let staged = host.profiles_calls_to(METHOD_STAGE_API_TURN);
    assert_eq!(staged.len(), 2);
    assert_staged(&staged[0], sid, first, "acc-a", false);
    assert_staged(&staged[1], sid, &next, "acc-b", true);
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].model_config.model, next.route_model);
    assert!(turns[1].prompt.contains("Continue where you left off."));
    assert!(host.resume_reqs.lock().unwrap().is_empty());
    let accounts = host.acquire_requests.lock().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[1]["tried"], json!(["acc-a"]));
}

fn assert_staged(request: &Value, sid: &str, turn: &AdmittedTurn, account: &str, codemode: bool) {
    assert_eq!(request["session_id"], sid);
    assert_eq!(request["turn_id"], turn.room_turn_id);
    assert_eq!(request["account_id"], account);
    assert_eq!(request["binding"]["codemode_only"], codemode);
    assert_eq!(
        request.get("direct_tool").and_then(Value::as_str),
        codemode.then_some("code_exec")
    );
    assert_eq!(
        turn.route_model,
        format!("turn:{sid}:{}", turn.room_turn_id)
    );
}

async fn commit_switch_to_codemode_b(
    state: &RoomsState,
    host: &FakeHost,
    (room, sid): (&str, &str),
    first: &AdmittedTurn,
) {
    account_switch::on_account_switch(
        state,
        host,
        AccountSwitchEvent {
            session_id: sid.to_owned(),
            provider_id: "codex".into(),
            from_account_id: "acc-a".into(),
            loop_turn_id: Some(first.loop_turn_id),
        },
    )
    .await
    .unwrap();
    wake::wake_session(state, host, room, sid).await.unwrap();
    host.profile_api_bindings
        .lock()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .codemode_only = true;
    *host.selected_account.lock().unwrap() = Some("acc-b".into());
}

#[tokio::test]
async fn account_switch_with_unavailable_codemode_fails_closed_before_clearing_checkpoint_or_alias() {
    let (state, host, created) = codemode_switch_fixture().await;
    let (room, sid) = (created.room.id, created.root_session.id);

    let first = failed_api_turn(&state, &host, (&room, &sid)).await;
    commit_switch_to_codemode_b(&state, &host, (&room, &sid), &first).await;
    assert_eq!(host.profiles_calls_to(METHOD_STAGE_API_TURN).len(), 1);
    *host.codemode_admission_tool.lock().unwrap() = None;

    let prepared = prepare_turn(
        &host,
        &sid,
        WakeAction::Start {
            turn_id: "turn-2".into(),
            prompt: INPUT.into(),
            direct_steers: Vec::new(),
            images: Vec::new(),
            attachments: Vec::new(),
            step_budget: None,
            provenance: None,
            model: Ok(Box::new(
                crate::profile::resolve_profile(&host, "test")
                    .await
                    .unwrap(),
            )),
        },
    )
    .await;
    assert!(!prepared.deferred_pre_dispatch);
    let err = prepared.run(&host, &sid).await.unwrap_err();
    assert_eq!(err.code, "codemode_unavailable");
    assert!(host.handoff_checkpoint.lock().unwrap().is_some());
    assert!(host.clears.lock().unwrap().is_empty());
    assert_eq!(host.profiles_calls_to(METHOD_STAGE_API_TURN).len(), 1);
    assert_eq!(
        handoff_state::read(&host, &sid)
            .await
            .unwrap()
            .unwrap()
            .route_model,
        first.route_model
    );
}

#[tokio::test]
async fn admission_probe_flip_after_preflight_keeps_carried_selection_without_reprobing() {
    let (state, host, created) = codemode_switch_fixture().await;
    let (room, sid) = (created.room.id, created.root_session.id);

    let first = failed_api_turn(&state, &host, (&room, &sid)).await;
    commit_switch_to_codemode_b(&state, &host, (&room, &sid), &first).await;
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: first.loop_turn_id + 1,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "Continued with carried direct_tool.".into(),
        },
    }));

    let barrier = host.barrier("service.dyna_profiles.stage_api_turn");
    let host_ref = &host;
    let wake_fut = wake::wake_session(&state, host_ref, &room, &sid);
    let flip_fut = async {
        barrier.entered.notified().await;
        assert_eq!(host_ref.codemode_admission_calls.lock().unwrap().len(), 1);
        *host_ref.codemode_admission_tool.lock().unwrap() = None;
        barrier.release.notify_one();
    };
    let (wake_res, ()) = tokio::join!(wake_fut, flip_fut);
    wake_res.unwrap();

    assert_eq!(host.codemode_admission_calls.lock().unwrap().len(), 1);
    assert_re_admitted(&host, &sid, &first).await;
}
