use std::sync::Mutex;

use nacho_contracts::agent::PreModelPayload;
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::TOPIC_PRE_MODEL_APPLIED;
use crate::models::{AppliedStep, LinkCallReq, TokenRecord};

#[derive(Default)]
struct Recorder {
    emitted: Mutex<Vec<(String, Value)>>,
}

impl Host for Recorder {
    fn call<'a>(
        &'a self,
        service: &'a str,
        _method: &'a str,
        _input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let err = HostError::new("service_not_found", service);
        Box::pin(async move { Err(err) })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((topic.to_owned(), data.clone()));
        Box::pin(async move { Ok(data) })
    }
}

fn token() -> TokenRecord {
    TokenRecord {
        room_id: "r1".to_owned(),
        session_id: "s1".to_owned(),
        revoked: false,
        created_at_ms: 0,
    }
}

fn payload(turn_id: u64, step: u32) -> Value {
    json!({"session_id": "box-local", "turn_id": turn_id, "step": step, "messages": []})
}

async fn emitted_for(turn_id: u64, step: u32, applied: Option<AppliedStep>) -> Vec<(String, Value)> {
    let host = Recorder::default();
    api::host_route(&host, &token(), "pre_model", payload(turn_id, step), applied)
        .await
        .unwrap();
    host.emitted.into_inner().unwrap()
}

#[test]
fn the_call_envelope_decodes_with_and_without_applied() {
    let bare: LinkCallReq =
        serde_json::from_value(json!({"service": "host", "method": "pre_model"})).unwrap();
    assert_eq!(bare.applied, None);
    let null: LinkCallReq = serde_json::from_value(
        json!({"service": "host", "method": "pre_model", "payload": null, "applied": null}),
    )
    .unwrap();
    assert_eq!(null.applied, None);
    let named: LinkCallReq = serde_json::from_value(
        json!({"service": "host", "method": "pre_model", "applied": {"turn_id": 3, "step": 7}}),
    )
    .unwrap();
    assert_eq!(named.applied, Some(AppliedStep { turn_id: 3, step: 7 }));
}

#[tokio::test]
async fn the_applied_event_carries_the_token_session_and_precedes_the_pre_model_emit() {
    let applied = Some(AppliedStep { turn_id: 1, step: 2 });
    let emitted = emitted_for(1, 3, applied).await;
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0].0, TOPIC_PRE_MODEL_APPLIED);
    assert_eq!(
        emitted[0].1,
        json!({"session_id": "s1", "turn_id": 1, "step": 2})
    );
    assert_eq!(emitted[1].0, topics::AGENT_PRE_MODEL);
    let sent: PreModelPayload = serde_json::from_value(emitted[1].1.clone()).unwrap();
    assert_eq!(sent.session_id, "s1");
}

#[tokio::test]
async fn a_call_without_applied_acknowledges_everything_before_its_step() {
    let mid = emitted_for(2, 4, None).await;
    assert_eq!(mid[0].1, json!({"session_id": "s1", "turn_id": 2, "step": 3}));
    let first = emitted_for(2, 1, None).await;
    assert_eq!(
        first[0].1,
        json!({"session_id": "s1", "turn_id": 1, "step": u32::MAX})
    );
}
