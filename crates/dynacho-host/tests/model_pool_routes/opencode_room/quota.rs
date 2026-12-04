use dyna_accounts_contracts::{AccountSwitchEvent, SET_SOFT_PIN, TOPIC_ACCOUNT_SWITCH};
use nacho_kernel::{BoxFuture, Context, Manifest, PluginInstance};

use super::super::PROMPT;
use super::*;

const SETTLED: &str = dyna_rooms::TOPIC_SESSION_TURN_SETTLED;

#[test]
fn live_root_context_is_not_a_request_or_part_of_the_quota_trigger() {
    let old = "real old prompt";
    let context = "Contacts: you=root, parent=owner\nTurn started: 2026-12-04 10:18 UTC (10:18 owner time).";
    let wire = json!({"messages": [
        {"role": "user", "content": old},
        {"role": "user", "content": REFUSAL_PROMPT},
        {"role": "user", "content": context}
    ]});
    assert_eq!(user_prompts(&wire).collect::<Vec<_>>(), [old, REFUSAL_PROMPT]);
    assert!(quota_prompt(&wire));
}

struct QuotaEvents(mpsc::UnboundedSender<(String, Value)>);

impl PluginInstance for QuotaEvents {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.quota-route-events".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.subscribe(TOPIC_ACCOUNT_SWITCH)?;
            ctx.subscribe(SETTLED)?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        payload: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.0
                .send((topic.to_owned(), payload.parse_json()?))
                .unwrap();
            Ok(())
        })
    }
}

async fn quota_events(kernel: &Kernel) -> mpsc::UnboundedReceiver<(String, Value)> {
    let (tx, rx) = mpsc::unbounded_channel();
    kernel
        .register_plugin(Arc::new(QuotaEvents(tx)), Payload::empty())
        .await
        .unwrap();
    rx
}

async fn expect_event(events: &mut mpsc::UnboundedReceiver<(String, Value)>, topic: &str) -> Value {
    let (actual, value) = timeout(LIMIT, events.recv()).await.unwrap().unwrap();
    assert_eq!(actual, topic, "{value}");
    value
}

#[tokio::test]
async fn continuing_loop_quota_refusal_limits_the_account_without_authorizing_rooms() {
    let mut fixture = RoomHost::boot(Reply::QuotaOnFollowup).await;
    let kernel = &fixture.host.kernel;
    let mut events = quota_events(kernel).await;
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

    assert_switch_event(&mut events, &sid, &pin.id).await;
    assert_spent_with_alternative(kernel, &pin.id).await;
    let marker: KvGetRes = call(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({"namespace": "dyna_rooms_sess", "key": format!("fresh/{sid}")}),
    )
    .await;
    assert!(marker.value.is_none());
    assert!(events.try_recv().is_err());
    fixture.shutdown().await;
}

#[tokio::test]
async fn continuing_rooms_quota_refusal_starts_a_separate_turn_without_replaying_the_dm() {
    let mut fixture = RoomHost::boot(Reply::QuotaOnFollowup).await;
    let kernel = &fixture.host.kernel;
    let mut events = quota_events(kernel).await;
    let (sid, pin) = room(kernel).await;
    let room_id = pin_room_account(kernel, &sid, &pin).await;
    post_dm(kernel, (&room_id, &sid), PROMPT).await;
    let first = expect_event(&mut events, SETTLED).await;
    assert_eq!(first["outcome"], "completed", "{first}");
    assert_pinned_route(&fixture.requests.try_recv().unwrap(), &sid, &pin);

    post_dm(kernel, (&room_id, &sid), REFUSAL_PROMPT).await;
    assert_switch_event(&mut events, &sid, &pin.id).await;
    assert_rooms_continuation(&mut events, &sid, &first).await;
    let refused = fixture.requests.try_recv().unwrap();
    assert_pinned_route(&refused, &sid, &pin);
    assert!(quota_prompt(&refused.req));
    let continuation = fixture.requests.try_recv().unwrap();
    assert_continuation_wire(&continuation, &pin);
    assert!(fixture.requests.try_recv().is_err());
    assert!(events.try_recv().is_err());
    assert_spent_with_alternative(kernel, &pin.id).await;
    fixture.shutdown().await;
}

async fn pin_room_account(kernel: &Kernel, sid: &str, pin: &Pin) -> String {
    kernel
        .call_service(
            ACCOUNTS_SERVICE,
            SET_SOFT_PIN,
            Payload::json(&json!({"session_id":sid,"provider_id":PROVIDER,"account_id":pin.id}))
                .unwrap(),
        )
        .await
        .unwrap();
    let room: Value = call(kernel, ROOMS, "get_session_room", json!({"session_id":sid})).await;
    room["room_id"].as_str().unwrap().to_owned()
}

async fn post_dm(kernel: &Kernel, (room_id, sid): (&str, &str), text: &str) {
    let _: Value = call(
        kernel,
        ROOMS,
        "owner_dm",
        json!({"room_id":room_id,"session_id":sid,"text":text}),
    )
    .await;
}

async fn assert_switch_event(
    events: &mut mpsc::UnboundedReceiver<(String, Value)>,
    sid: &str,
    account: &str,
) {
    let switch: AccountSwitchEvent =
        serde_json::from_value(expect_event(events, TOPIC_ACCOUNT_SWITCH).await).unwrap();
    assert_eq!(switch.session_id, sid);
    assert_eq!(switch.provider_id, PROVIDER);
    assert_eq!(switch.from_account_id, account);
    assert_eq!(switch.loop_turn_id, Some(2));
}

async fn assert_rooms_continuation(
    events: &mut mpsc::UnboundedReceiver<(String, Value)>,
    sid: &str,
    first: &Value,
) {
    let outcomes = [
        expect_event(events, SETTLED).await,
        expect_event(events, SETTLED).await,
    ];
    let failed = outcomes
        .iter()
        .find(|event| event["outcome"] == "failed")
        .unwrap();
    let completed = outcomes
        .iter()
        .find(|event| event["outcome"] == "completed")
        .unwrap();
    assert_eq!(failed["session_id"], sid);
    assert_eq!(completed["session_id"], sid);
    assert_ne!(first["turn_id"], failed["turn_id"]);
    assert_ne!(first["turn_id"], completed["turn_id"]);
    assert_ne!(failed["turn_id"], completed["turn_id"]);
    assert!(
        failed["error"].as_str().unwrap().contains("HTTP 429"),
        "{failed}"
    );
    assert_eq!(completed["final_text"], ANSWER);
}

fn assert_continuation_wire(wire: &Received, pin: &Pin) {
    let target = KEYS.iter().find(|key| **key != pin.key).unwrap();
    assert_eq!(
        wire.headers[header::AUTHORIZATION].to_str().unwrap(),
        format!("Bearer {target}")
    );
    let users: Vec<_> = user_prompts(&wire.req).collect();
    let [inline] = users.as_slice() else {
        panic!("expected one user message, got {users:?}");
    };
    let (history, current) = inline.split_once("\n\nUser message:\n").unwrap();
    assert!(history.contains(REFUSAL_PROMPT));
    assert_eq!(current, "Continue where you left off.");
}

async fn assert_spent_with_alternative(kernel: &Kernel, account_id: &str) {
    let snapshot: RoutingSnapshotRes = call(
        kernel,
        ACCOUNTS_SERVICE,
        ROUTING_SNAPSHOT,
        json!({"provider_id": PROVIDER, "model": MODEL}),
    )
    .await;
    let refused = snapshot
        .accounts
        .iter()
        .find(|account| account.account_id == account_id)
        .unwrap();
    assert!(
        refused.state == "spent" && refused.rank.is_none() && refused.deadline.is_some(),
        "vendor 429 did not reach Accounts: {refused:?}"
    );
    assert!(
        snapshot
            .accounts
            .iter()
            .any(|account| account.account_id != account_id && account.rank.is_some())
    );
}
