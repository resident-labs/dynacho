use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::agent::LoopPhase;
use nacho_contracts::services;

use super::*;
use crate::wake::SettleRequest;
use crate::{account_switch, handoff_prepare, profile::TurnModel};

#[tokio::test]
async fn switch_settlement_queues_one_continuation_without_reset_or_file_write() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, session) = (&created.room.id, &created.root_session.id);
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id":room,"session_id":session,"text":"initial task"}),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, &host, room, session, "t1").await;
    account_switch::on_account_switch(
        &host,
        json!({"session_id":session,"provider_id":"codex","from_account_id":"acc-a"}),
    )
    .await
    .unwrap();
    host.wakes.lock().unwrap().clear();
    wake::settle_active_turn(
        &state,
        &host,
        SettleRequest {
            room_id: room.clone(),
            session_id: session.clone(),
            turn_id: "t1".to_owned(),
            outcome: TurnOutcome::Failed,
            cause: TurnCause::None,
            final_text: String::new(),
            error: "quota".to_owned(),
        },
    )
    .await
    .unwrap();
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
    assert_eq!(runtime.queued_steers.len(), 1);
    assert_eq!(
        runtime.queued_steers[0].prompt,
        "Continue where you left off."
    );
    assert_eq!(runtime.replies_owed.len(), 1);
    assert_eq!(runtime.switch_source.unwrap().from_account_id, "acc-a");
}

const ACP: &str = "service.mock.cli";

fn prior_cli(host: &FakeHost) {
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
    prior_cli(&host);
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
        prior_cli(&host);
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
