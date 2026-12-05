use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::agent::LoopPhase;
use nacho_contracts::services;

use super::*;
use crate::models::SessionRuntime;
use crate::wake::SettleRequest;
use crate::{account_switch, handoff_prepare, profile::TurnModel};

mod codemode;

async fn settle_account_switch(cause: TurnCause) -> SessionRuntime {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, session) = (&created.room.id, &created.root_session.id);
    post_dm(&state, &host, (room, session), "initial task").await;
    claim_pending_as_orphan(&state, &host, room, session, "t1").await;
    account_switch::remember(
        &host,
        session,
        account_switch::FreshSwitchRecord {
            provider_id: "codex".to_owned(),
            from_account_id: "acc-a".to_owned(),
            room_turn_id: Some("t1".to_owned()),
        },
    )
    .await
    .unwrap();
    host.wakes.lock().unwrap().clear();
    let out = wake::settle_active_turn(
        &state,
        &host,
        SettleRequest {
            room_id: room.clone(),
            session_id: session.clone(),
            turn_id: "t1".to_owned(),
            outcome: TurnOutcome::Failed,
            cause,
            final_text: String::new(),
            error: "quota".to_owned(),
        },
    )
    .await
    .unwrap();
    assert!(out.replies.is_empty());
    assert!(host.clears.lock().unwrap().is_empty());
    assert!(host.local_writes.lock().unwrap().is_empty());
    assert_eq!(
        *host.wakes.lock().unwrap(),
        [(room.clone(), session.clone())]
    );
    let runtime = load_session(&state, &host, room, session)
        .await
        .unwrap()
        .value;
    assert_eq!(
        runtime.continuation,
        Some(account_switch::Continuation::AccountChange {
            provider: "codex".into(),
            from: "acc-a".into(),
        })
    );
    runtime
}

#[tokio::test]
async fn switch_without_unsent_proof_consumes_input_and_queues_one_continuation() {
    for cause in [TurnCause::None, TurnCause::InputRecorded] {
        let runtime = settle_account_switch(cause).await;
        assert_eq!(runtime.open_deliveries[0].state, DeliveryState::Read);
        assert_eq!(runtime.open_deliveries[0].turn.as_deref(), Some("t1"));
        assert_eq!(runtime.queued_steers.len(), 1);
        assert_eq!(
            runtime.queued_steers[0].prompt,
            "Continue where you left off."
        );
        assert_eq!(runtime.replies_owed.len(), 1);
    }
}

#[tokio::test]
async fn confirmed_switch_retries_proven_unsent_input_without_a_continuation_prompt() {
    let runtime = settle_account_switch(TurnCause::InputUnsent).await;
    let retried = &runtime.open_deliveries[0];
    assert_eq!(retried.state, DeliveryState::Pending);
    assert!(retried.turn.is_none() && retried.wake);
    assert!(!retried.steered);
    assert_eq!(retried.reply.kind, dyna_room::types::ReplyKind::Final);
    assert!(runtime.queued_steers.is_empty());
    assert!(runtime.replies_owed.is_empty());
}

#[tokio::test]
async fn a_switch_during_prepare_keeps_the_queued_steers_when_the_claim_read_fails() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = switch_test_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    *host.profile_runtimes.lock().unwrap() = [("test".into(), "cli".into())].into();
    *host.account_providers.lock().unwrap() = serde_json::from_value(json!([
        {"id":"mock","name":"Mock","icon":"","service":ACP,"runtime_id":"cli"}
    ]))
    .unwrap();
    complete_on(&host, sid, "acc-a");
    post_dm(&state, &host, (room, sid), "Start on account A.").await;
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    owner_call(
        &state,
        &host,
        "steer_session",
        json!({ "room_id": room, "session_id": sid, "text": "Also read the logs." }),
    )
    .await
    .unwrap();

    *host.acquire_switch_from.lock().unwrap() = Some("acc-a".into());
    host.wakes.lock().unwrap().clear();
    let barrier = host.barrier(&format!(
        "{}.{}",
        dyna_accounts_contracts::ACCOUNTS_SERVICE,
        dyna_accounts_contracts::ACQUIRE_ACCOUNT
    ));
    let wake = wake::wake_session(&state, &host, room, sid);
    let (wake_res, ()) = tokio::join!(wake, async {
        barrier.entered.notified().await;
        *host
            .fail_next_session_list
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
        barrier.release.notify_one();
    });
    wake_res.unwrap();

    assert_eq!(
        host.turn_reqs.lock().unwrap().len(),
        1,
        "the deferred turn still reached the model"
    );
    let runtime = load_session(&state, &host, room, sid).await.unwrap().value;
    assert!(runtime.active_turn.is_none());
    let steers: Vec<&str> = runtime
        .queued_steers
        .iter()
        .map(|steer| steer.prompt.as_str())
        .collect();
    assert_eq!(
        steers,
        ["Also read the logs."],
        "the switch settlement dropped the steers taken at the claim"
    );
    assert_eq!(
        runtime.continuation,
        Some(account_switch::Continuation::AccountChange {
            provider: "mock".into(),
            from: "acc-a".into(),
        })
    );
}

#[tokio::test]
async fn failed_switch_marker_delete_does_not_reclassify_later_workspace_denial() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = switch_test_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    *host.profile_runtimes.lock().unwrap() = [("test".into(), "cli".into())].into();
    *host.account_providers.lock().unwrap() = serde_json::from_value(json!([
        {"id":"mock","name":"Mock","icon":"","service":ACP,"runtime_id":"cli"}
    ]))
    .unwrap();
    complete_on(&host, sid, "acc-a");
    post_dm(&state, &host, (room, sid), "Complete on account A.").await;
    wake::wake_session(&state, &host, room, sid).await.unwrap();

    let key = account_switch::fresh_key(sid);
    *host.fail_delete_key.lock().unwrap() = Some(key.clone());
    *host.acquire_switch_from.lock().unwrap() = Some("acc-a".into());
    host.set_now_ms(host.now_ms() + 60_000);
    post_dm(
        &state,
        &host,
        (room, sid),
        "Move this request to account B.",
    )
    .await;
    host.wakes.lock().unwrap().clear();
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_eq!(host.turn_reqs.lock().unwrap().len(), 1);
    assert_eq!(*host.wakes.lock().unwrap(), [(room.clone(), sid.clone())]);
    complete_on(&host, sid, "acc-b");
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    let marker: Value = store::get_kv(&host, store::NS_SESS, &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(marker["from_account_id"], "acc-a");
    assert!(account_switch::source(&host, sid).await.unwrap().is_none());
    {
        let turns = host.turn_reqs.lock().unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].model_config.account_id.as_deref(), Some("acc-b"));
        assert!(turns[1].prompt.contains("Move this request to account B."));
    }
    assert_workspace_denial(&state, &host, (room, sid), 2).await;
}

#[tokio::test]
async fn legacy_switch_marker_does_not_authorize_a_continuation() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = switch_test_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    store::put_kv(
        &host,
        store::NS_SESS,
        &account_switch::fresh_key(sid),
        &json!({"provider_id":"mock","from_account_id":"acc-a","at":host.now_ms()}),
    )
    .await
    .unwrap();
    assert_workspace_denial(&state, &host, (room, sid), 0).await;
}

async fn switch_test_room(state: &RoomsState, host: &FakeHost) -> CreateRoomRes {
    decode(
        owner_call(
            state,
            host,
            "create_room",
            json!({"name":"account switch", "root_profile":"test", "runtime":"incus-a"}),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

fn complete_on(host: &FakeHost, sid: &str, account: &str) {
    *host.selected_account.lock().unwrap() = Some(account.to_owned());
    *host.native_binding.lock().unwrap() = Some(json!({
        "unusable":false, "in_flight":false,
        "last_prompt":{"turn_id":1,"outcome":"accepted"}
    }));
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.to_owned(),
        turn_id: 1,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: format!("Completed on {account}."),
        },
    }));
}

async fn post_dm(state: &RoomsState, host: &FakeHost, (room, sid): (&str, &str), text: &str) {
    owner_call(
        state,
        host,
        "owner_dm",
        json!({"room_id":room,"session_id":sid,"text":text}),
    )
    .await
    .unwrap();
}

async fn assert_workspace_denial(
    state: &RoomsState,
    host: &FakeHost,
    (room, sid): (&str, &str),
    prior_dispatches: usize,
) {
    const DENIED: &str = "Workspace access denied for this turn.";
    *host.sandbox_instance_id.lock().unwrap() = Some("denied-box".to_owned());
    *host.workspace_prepare_error.lock().unwrap() = Some(DENIED.to_owned());
    host.set_now_ms(host.now_ms() + 60_000);
    post_dm(
        state,
        host,
        (room, sid),
        "A distinct DM on the denied workspace.",
    )
    .await;
    host.wakes.lock().unwrap().clear();
    wake::wake_session(state, host, room, sid).await.unwrap();
    assert!(host.wakes.lock().unwrap().is_empty());
    assert!(account_switch::source(host, sid).await.unwrap().is_none());
    wake::wake_session(state, host, room, sid).await.unwrap();
    assert_eq!(host.turn_reqs.lock().unwrap().len(), prior_dispatches);
    assert!(host.resume_reqs.lock().unwrap().is_empty());
    let feed = store::read_feed(host, room, 0, None).await.unwrap();
    let replies: Vec<_> = feed
        .iter()
        .filter(|entry| entry.from.session_id() == Some(sid))
        .collect();
    assert_eq!(replies.len(), prior_dispatches + 1);
    let reply = replies.last().unwrap();
    assert!(matches!(
        reply.post.home,
        dyna_room::types::Conversation::Dm { .. }
    ));
    assert!(reply.post.text.contains(DENIED));
}

const ACP: &str = "service.mock.cli";

async fn prior_cli(host: &FakeHost) {
    assert_eq!(
        crate::handoff_boundary::ensure(host, "s1").await.unwrap(),
        0
    );
    *host.account_providers.lock().unwrap() = serde_json::from_value(json!([
        {"id":"old-cli","name":"old-cli","icon":"","service":ACP,"runtime_id":"cli"},
        {"id":"codex","name":"codex","icon":"","service":"service.mock.api"}
    ]))
    .unwrap();
    *host.handoff_checkpoint.lock().unwrap() = Some(
        serde_json::from_value(json!({
            "session_id":"s1", "turn_id":7, "step":1, "max_steps":32,
            "phase":LoopPhase::Completed{answer:"old".into()}, "messages":[],
            "model_config":{"provider":"old-cli","model":"old","account_id":"acc-a"}
        }))
        .unwrap(),
    );
    *host.native_binding.lock().unwrap() = Some(json!({
        "owner":{"provider_id":"old-cli","account_id":"acc-a","native_session_id":"old-id"},
        "unusable":false,"in_flight":false
    }));
    *host.selected_account.lock().unwrap() = Some("acc-b".into());
    host.session_events.lock().unwrap().push(json!({
        "seq":19,"session_id":"s1","kind":"user_message","payload":{"content":"previous user input"}
    }));
}

fn api_target(context_window: u32) -> (TurnModel, RunTurnReq) {
    let model: TurnModel = serde_json::from_value(json!({
        "model_config":{"provider":dyna_session_contracts::PROFILES_SERVICE,"model":"api"},
        "api_binding":{"provider_id":"codex","model":"new"},
        "context_window":context_window
    }))
    .unwrap();
    let req = RunTurnReq {
        session_id: "s1".into(),
        prompt: "real request".into(),
        images: Vec::new(),
        attachments: Vec::new(),
        model_config: model.model_config.clone(),
        max_steps: 32,
        step_budget: None,
        supports_vision: model.supports_vision,
        context_window: model.context_window,
    };
    (model, req)
}

#[tokio::test]
async fn cli_to_api_clears_both_histories_and_stages_exact_admitted_account() {
    let host = FakeHost::default();
    prior_cli(&host).await;
    let (model, mut request) = api_target(100_000);
    handoff_prepare::prepare(&host, "s1", "next", model, &mut request)
        .await
        .unwrap();
    assert_eq!(
        *host.clears.lock().unwrap(),
        [
            (services::LOOP.to_owned(), json!({"session_id":"s1"})),
            (
                ACP.to_owned(),
                json!({"session_id":"s1","provider_id":"old-cli","account_id":"acc-a"})
            ),
        ]
    );
    assert!(request.prompt.contains("previous user input"));
    assert!(request.prompt.ends_with("\n\nUser message:\nreal request"));
    assert_eq!(request.model_config.account_id.as_deref(), Some("acc-b"));
    assert_eq!(
        host.acquire_requests.lock().unwrap()[0]["provider_id"],
        "codex"
    );
    assert_eq!(host.acquire_requests.lock().unwrap()[0]["model"], "new");
}

#[tokio::test]
async fn insufficient_budget_or_failed_loop_clear_never_releases_native_owner() {
    for window in [1, 100_000] {
        let host = FakeHost::default();
        prior_cli(&host).await;
        *host.clear_failure.lock().unwrap() = Some(services::LOOP.to_owned());
        let (model, mut request) = api_target(window);
        let error = handoff_prepare::prepare(&host, "s1", "next", model, &mut request)
            .await
            .unwrap_err();
        assert_eq!(request.prompt, "real request");
        if window == 1 {
            assert_eq!(error.code, "context_handoff_budget");
            assert!(host.clears.lock().unwrap().is_empty());
        } else {
            assert_eq!(error.code, "reset_failed");
            assert_eq!(host.clears.lock().unwrap().len(), 1);
        }
        assert!(
            crate::handoff_state::read(&host, "s1")
                .await
                .unwrap()
                .is_none()
        );
    }
}

async fn prepare_native_refusal(host: &FakeHost, sid: &str, reason: &str) {
    use crate::handoff_state::{self, AdmittedTurn, BoundModel, Delivery};
    handoff_state::save(
        host,
        sid,
        &AdmittedTurn {
            binding: BoundModel {
                provider: "old-cli".into(),
                model: "new".into(),
                account: "acc-a".into(),
                reasoning: None,
                runtime: Some("cli".into()),
            },
            room_turn_id: "t1".into(),
            loop_turn_id: 8,
            route_provider: "old-cli".into(),
            route_model: "new".into(),
            acp_direct_tool: None,
            delivery: Delivery::Pending,
            had_prefix: false,
        },
    )
    .await
    .unwrap();
    *host.native_binding.lock().unwrap() = Some(json!({
        "unusable": true, "in_flight": false, "last_prompt": {
            "turn_id": 8, "outcome": "refused_before_prompt", "refusal_reason": (!reason.is_empty()).then_some(reason)
        }
    }));
}

#[tokio::test]
async fn correlated_definitive_native_refusal_queues_one_same_account_continuation() {
    use crate::handoff_state;

    for (reason, should_retry) in [
        ("model_switch_unsupported", true),
        ("native_session_lost", true),
        ("same_native_id_returned", false),
        ("", false),
    ] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        prior_cli(&host).await;
        let created = setup_room(&state, &host).await;
        let (room, sid) = (&created.room.id, &created.root_session.id);
        owner_call(
            &state,
            &host,
            "owner_post",
            json!({"room_id":room,"text":"change model"}),
        )
        .await
        .unwrap();
        claim_pending_as_orphan(&state, &host, room, sid, "t1").await;
        prepare_native_refusal(&host, sid, reason).await;
        host.wakes.lock().unwrap().clear();
        handoff_state::finish(&host, sid, "t1").await.unwrap();
        wake::settle_active_turn(
            &state,
            &host,
            SettleRequest {
                room_id: room.clone(),
                session_id: sid.clone(),
                turn_id: "t1".into(),
                outcome: TurnOutcome::Failed,
                cause: TurnCause::InputRecorded,
                final_text: String::new(),
                error: reason.into(),
            },
        )
        .await
        .unwrap();
        let runtime = load_session(&state, &host, room, sid).await.unwrap().value;
        assert_eq!(runtime.queued_steers.len(), usize::from(should_retry));
        assert_eq!(host.wakes.lock().unwrap().len(), usize::from(should_retry));
        if should_retry {
            assert_eq!(
                runtime.continuation,
                Some(account_switch::Continuation::NativeRecovery {
                    provider: "old-cli".into(),
                    account: "acc-a".into(),
                })
            );
        }
    }
}

#[tokio::test]
async fn a_matching_api_checkpoint_prevents_a_second_prepend_without_proving_acceptance() {
    use crate::handoff_state::{self, Delivery};

    let host = FakeHost::default();
    prior_cli(&host).await;
    let (model, mut requested) = api_target(100_000);
    handoff_prepare::prepare(&host, "s1", "first", model, &mut requested)
        .await
        .unwrap();
    let stored = handoff_state::read(&host, "s1").await.unwrap().unwrap();
    assert!(stored.had_prefix);
    *host.handoff_checkpoint.lock().unwrap() = Some(
        serde_json::from_value(json!({
            "session_id":"s1", "turn_id":stored.loop_turn_id, "step":0, "max_steps":32,
            "phase":LoopPhase::PendingModel,
            "model_config":requested.model_config,
            "messages":[{"role":"user","content":requested.prompt}]
        }))
        .unwrap(),
    );
    handoff_state::finish(&host, "s1", "first").await.unwrap();
    let stored = handoff_state::read(&host, "s1").await.unwrap().unwrap();
    assert!(stored.delivery == Delivery::Pending);
    let (model, mut followup) = api_target(100_000);
    followup.prompt = "unmodified next user input".to_owned();
    host.clears.lock().unwrap().clear();
    handoff_prepare::prepare(&host, "s1", "second", model, &mut followup)
        .await
        .unwrap();
    assert_eq!(followup.prompt, "unmodified next user input");
    assert!(host.clears.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wake_after_facts_read_failure_finishes_the_pending_settlement_without_running() {
    use crate::turn_settlement::{self, PendingSettlement};

    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    prior_cli(&host).await;
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id":room,"session_id":sid,"text":"change model"}),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, &host, room, sid, "t1").await;
    prepare_native_refusal(&host, sid, "model_switch_unsupported").await;
    let facts = host
        .native_binding
        .lock()
        .unwrap()
        .replace(json!({"in_flight":false}));
    let mut pending = PendingSettlement::failed("model switch unsupported".into());
    pending.input_recorded = true;
    let ids = (room.as_str(), sid.as_str(), "t1");
    assert!(
        turn_settlement::save(&state, &host, ids, pending.clone())
            .await
            .unwrap()
    );
    assert!(
        turn_settlement::finish(&state, &host, ids, pending)
            .await
            .is_err()
    );
    let runtime = load_session(&state, &host, room, sid).await.unwrap().value;
    assert!(!runtime.active_turn.as_ref().unwrap().parked);
    assert!(runtime.active_turn.unwrap().settlement.is_some());
    assert!(
        !host
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
    );

    *host.native_binding.lock().unwrap() = facts;
    host.wakes.lock().unwrap().clear();
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_reconciled_native_refusal(&state, &host, room, sid).await;
}

async fn assert_reconciled_native_refusal(
    state: &RoomsState,
    host: &FakeHost,
    room: &str,
    sid: &str,
) {
    let runtime = load_session(state, host, room, sid).await.unwrap().value;
    assert!(runtime.active_turn.is_none());
    assert_eq!(runtime.queued_steers.len(), 1);
    assert_eq!(runtime.replies_owed.len(), 1);
    assert!(
        runtime
            .open_deliveries
            .iter()
            .all(|delivery| delivery.state != DeliveryState::Pending)
    );
    assert_eq!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
            .count(),
        1
    );
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(host.resume_reqs.lock().unwrap().is_empty());
}
