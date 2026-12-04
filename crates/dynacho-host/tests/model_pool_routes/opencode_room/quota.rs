use super::super::PROMPT;
use super::*;

#[tokio::test]
async fn continuing_loop_quota_refusal_limits_the_account_and_queues_a_switch() {
    let mut fixture = RoomHost::boot(Reply::QuotaOnFollowup).await;
    let kernel = &fixture.host.kernel;
    let (sid, pin) = room(kernel).await;
    let run = |prompt: &str| {
        call::<TurnRes>(
            kernel,
            services::LOOP,
            "run_turn",
            json!({
                "session_id": sid, "prompt": prompt,
                "model_config": { "provider": dyna_profiles::SERVICE, "model": PROFILE, "account_id": pin.id },
            }),
        )
    };

    let first = timeout(LIMIT, run(PROMPT)).await.unwrap();
    assert_eq!(first.turn_id, 1);
    assert_eq!(
        first.phase,
        LoopPhase::Completed {
            answer: ANSWER.to_owned()
        }
    );
    assert_pinned_request(&fixture.requests.try_recv().unwrap(), &sid, &pin);
    assert_account_ready(kernel, &pin.id).await;

    let refusal = timeout(LIMIT, run(REFUSAL_PROMPT)).await.unwrap();
    assert_eq!(refusal.turn_id, 2);
    assert!(
        matches!(&refusal.phase, LoopPhase::Failed { error } if error.contains("HTTP 429")),
        "expected the loop to fail with the vendor 429, got {:?}",
        refusal.phase
    );
    assert_pinned_request(&fixture.requests.try_recv().unwrap(), &sid, &pin);
    assert!(
        fixture.requests.try_recv().is_err(),
        "refusal unexpectedly retried the vendor"
    );

    assert_quota_switch(kernel, &sid, &pin.id).await;
    fixture.shutdown().await;
}

async fn assert_quota_switch(kernel: &Kernel, sid: &str, account_id: &str) {
    let snapshot: RoutingSnapshotRes = call(
        kernel,
        ACCOUNTS_SERVICE,
        ROUTING_SNAPSHOT,
        json!({"provider_id": PROVIDER, "model": MODEL}),
    )
    .await;
    let marker: KvGetRes = call(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({"namespace": "dyna_rooms_sess", "key": format!("fresh/{sid}")}),
    )
    .await;
    let refused = snapshot
        .accounts
        .iter()
        .find(|account| account.account_id == account_id)
        .unwrap();
    assert!(
        refused.state == "spent" && refused.rank.is_none() && refused.deadline.is_some(),
        "vendor 429 did not reach Accounts: {refused:?}; Rooms switch marker: {:?}",
        marker.value
    );
    assert!(
        snapshot
            .accounts
            .iter()
            .any(|account| account.account_id != account_id && account.rank.is_some())
    );
    let switch = marker
        .value
        .expect("continuing vendor refusal should queue an Accounts switch in Rooms");
    assert_eq!(switch["provider_id"], PROVIDER);
    assert_eq!(switch["from_account_id"], account_id);
}
