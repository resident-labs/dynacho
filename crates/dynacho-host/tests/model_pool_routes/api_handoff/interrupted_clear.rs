use nacho_contracts::tools::TurnStatusRes;

use super::*;

const INTERRUPTED: &str = "Unfinished request with marker Fir-72.";
const FRESH: &str = "Open a fresh conversation with marker Quartz-49.";

#[tokio::test]
async fn rooms_clear_discards_idle_pending_checkpoint_but_preserves_manual_history() {
    let mut fixture = SwitchingRoom::new().await;
    let interrupted = leave_pending_model(&fixture).await;
    let seq = fixture
        .events()
        .await
        .into_iter()
        .find_map(|event| {
            (event.kind == "user_message" && event.payload["content"] == INTERRUPTED)
                .then_some(event.seq)
        })
        .unwrap();
    assert!(fixture.upstream.requests.try_recv().is_err());
    assert!(fixture.settled.try_recv().is_err());

    fixture.clear_context().await;
    let cleared = fixture.checkpoint().await;
    assert_eq!(cleared.turn_id, interrupted.turn_id);
    assert_eq!(cleared.phase, LoopPhase::Idle);
    assert_eq!(cleared.step, 0);
    assert!(cleared.messages.is_empty());

    let result = fixture.send_feed(FRESH).await;
    assert_eq!(result["outcome"], "completed", "{result}");
    assert_eq!(result["final_text"], ANSWER);
    assert_eq!(fixture.checkpoint().await.turn_id, interrupted.turn_id + 1);
    assert_fresh_wire(
        &fixture.upstream.requests.try_recv().unwrap(),
        fixture.target_key,
    );

    let item = fixture.read_history(seq).await;
    assert_eq!(item["kind"], "user_message");
    assert_eq!(item["text"], INTERRUPTED);
    assert!(fixture.upstream.requests.try_recv().is_err());
    assert!(fixture.settled.try_recv().is_err());
    fixture.upstream.shutdown().await;
}

async fn leave_pending_model(fixture: &SwitchingRoom) -> TurnRes {
    let kernel = &fixture.upstream.host.kernel;
    let turn: TurnRes = timeout(
        LIMIT,
        call(
            kernel,
            services::LOOP,
            "run_turn",
            json!({
                "session_id": fixture.sid, "prompt": INTERRUPTED, "step_budget": 0,
                "model_config": {
                    "provider": dyna_profiles::SERVICE, "model": PROFILE,
                    "account_id": fixture.target_account
                }
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(turn.phase, LoopPhase::PendingModel, "{turn:?}");
    let checkpoint = fixture.checkpoint().await;
    assert_eq!(checkpoint.turn_id, turn.turn_id);
    assert_eq!(checkpoint.phase, LoopPhase::PendingModel);
    assert!(
        checkpoint
            .messages
            .iter()
            .any(|message| message.role == "user" && message.content == INTERRUPTED)
    );
    let status: TurnStatusRes = call(
        kernel,
        services::LOOP,
        "turn_status",
        json!({
            "session_id": fixture.sid
        }),
    )
    .await;
    assert!(!status.running, "{status:?}");
    turn
}

fn assert_fresh_wire(wire: &Received, target_key: &str) {
    assert_eq!(
        wire.headers[header::AUTHORIZATION].to_str().unwrap(),
        format!("Bearer {target_key}")
    );
    let body = wire.req.to_string();
    assert!(body.contains(FRESH), "{body}");
    for earlier in [
        OLD_REQUEST,
        ANSWER,
        INTERRUPTED,
        "Provider context handoff.",
    ] {
        assert!(!body.contains(earlier), "unexpected {earlier:?} in {body}");
    }
}
