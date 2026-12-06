use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_workflows_core::{LEASE_MS, Lease, ServiceEventRow, WorkflowRunRecord, WorkflowState};
use serde_json::{Value, json};

use super::plugin::{call_api, wait_for_run_state, wait_for_service_ready};
use crate::engine::WorkflowEngine;
use crate::host::Host;
use crate::manifest::{RESP_SERVICE, ROOMS_SERVICE};
use crate::store;
use crate::tests::MockHost;
use crate::workers::TurnSettledEvent;

const HOLD_SCRIPT: &str = "export const meta = { name: 'hold', profiles: ['neon'] };\nserve(async () => { await agent('wait'); });";
const COUNT_SCRIPT: &str = "export const meta = { name: 'count', profiles: ['neon'] };\nserve(async (ev, k, st) => { const p = (await st.get()) ?? 0; await st.set(p + 1); });";

async fn start_service(engine: &Arc<WorkflowEngine>, host: &Arc<MockHost>, script: &str) -> String {
    let started = call_api(
        engine,
        host,
        "run",
        json!({ "room_id": "room_1", "script": script, "subscription_id": "sub_1" }),
    )
    .await
    .unwrap();
    let run_id = started["run"]["id"].as_str().unwrap().to_owned();
    wait_for_service_ready(engine, host, &run_id).await;
    run_id
}

fn row(id: i64, lease: Lease, attempts: u32) -> ServiceEventRow {
    ServiceEventRow {
        row_id: id,
        key: "k".to_owned(),
        event: json!({ "n": id }),
        attempts,
        lease,
        created_at_ms: id,
    }
}

async fn seed_row(host: &Arc<MockHost>, row: ServiceEventRow) {
    let host_dyn: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    store::update_service_queue(&*host_dyn, "sub_1", |q| {
        q.next_row_id = row.row_id;
        q.rows.push(row.clone());
    })
    .await
    .unwrap();
}

async fn queue_rows(host: &Arc<MockHost>) -> Vec<ServiceEventRow> {
    let host_dyn: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    store::get_service_queue(&*host_dyn, "sub_1")
        .await
        .unwrap()
        .rows
}

fn worker_starts(host: &MockHost) -> usize {
    host.calls_to(ROOMS_SERVICE, "start_session")
        .iter()
        .filter(|c| c["isolated_context"] == json!(true))
        .count()
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn overlapping_pumps_deliver_a_row_once() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    start_service(&engine, &host, HOLD_SCRIPT).await;
    seed_row(&host, row(1, Lease::default(), 0)).await;
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    tokio::join!(
        engine.pump_service_queue(Arc::clone(&host_dyn), "sub_1"),
        engine.pump_service_queue(Arc::clone(&host_dyn), "sub_1"),
    );
    settle().await;
    assert_eq!(worker_starts(&host), 1);
    let rows = queue_rows(&host).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attempts, 1);
    assert_eq!(rows[0].lease.claimed_by, engine.owner());
    engine.cancel_all();
    settle().await;
}

#[tokio::test]
async fn live_lease_is_not_redelivered_and_expired_lease_is_reclaimed() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let run_id = start_service(&engine, &host, COUNT_SCRIPT).await;
    let live = Lease {
        claimed_by: "dead-host".to_owned(),
        lease_until_ms: host.now_ms() + 5_000_000,
    };
    seed_row(&host, row(1, live, 1)).await;
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    engine
        .pump_service_queue(Arc::clone(&host_dyn), "sub_1")
        .await;
    settle().await;
    let rows = queue_rows(&host).await;
    assert_eq!(rows[0].lease.claimed_by, "dead-host");
    assert_eq!(rows[0].attempts, 1);
    host.advance_ms(5_000_001);
    engine
        .pump_service_queue(Arc::clone(&host_dyn), "sub_1")
        .await;
    for _ in 0..50 {
        if queue_rows(&host).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(queue_rows(&host).await.is_empty());
    let run = store::get_run(&*host_dyn, &run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.served.handled, 1);
}

#[tokio::test]
async fn dead_runs_claim_expires_and_recovery_drives_it_once() {
    let host = MockHost::new();
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let mut dead = WorkflowRunRecord {
        id: "wf_dead".to_owned(),
        room_id: "room_1".to_owned(),
        session_id: "ses_wf".to_owned(),
        starter: "ses_root".to_owned(),
        name: "dead".to_owned(),
        script: "export const meta = { name: 'dead', profiles: ['neon'] };\nreturn 7;".to_owned(),
        profiles: vec!["neon".to_owned()],
        state: WorkflowState::Running,
        version: 1,
        ..Default::default()
    };
    dead.lease.take("dead-host", host.now_ms());
    store::create_run(&*host_dyn, &dead, 0).await.unwrap();
    let engine = Arc::new(WorkflowEngine::new());
    engine.mount_recovery(Arc::clone(&host_dyn)).await;
    settle().await;
    let held = store::get_run(&*host_dyn, "wf_dead")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.state, WorkflowState::Running);
    assert_eq!(held.lease.claimed_by, "dead-host");
    host.advance_ms(LEASE_MS + 1);
    tokio::join!(
        engine.mount_recovery(Arc::clone(&host_dyn)),
        engine.mount_recovery(Arc::clone(&host_dyn)),
    );
    let status = wait_for_run_state(&engine, &host, "wf_dead", "done").await;
    assert_eq!(status["run"]["result"], Value::String("7".to_owned()));
    assert_eq!(status["run"]["claimed_by"], engine.owner());
    settle().await;
    assert_eq!(host.calls_to(RESP_SERVICE, "release").len(), 1);
}

#[tokio::test]
async fn handler_past_its_deadline_is_cancelled_and_counted_failed() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new().with_handler_deadline(Duration::from_millis(100)));
    let run_id = start_service(&engine, &host, HOLD_SCRIPT).await;
    seed_row(&host, row(1, Lease::default(), 0)).await;
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    engine
        .pump_service_queue(Arc::clone(&host_dyn), "sub_1")
        .await;
    for _ in 0..100 {
        if queue_rows(&host).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(queue_rows(&host).await.is_empty());
    let run = store::get_run(&*host_dyn, &run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.served.failed, 1);
    assert_eq!(run.served.handled, 0);
}

#[tokio::test]
async fn late_handler_cannot_ack_a_row_another_owner_took_over() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let worker: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let hook_worker = Arc::clone(&worker);
    host.set_worker_hook(move |id, _| {
        *hook_worker.lock().unwrap() = Some(id.to_owned());
    });
    let run_id = start_service(&engine, &host, HOLD_SCRIPT).await;
    seed_row(&host, row(1, Lease::default(), 0)).await;
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    engine
        .pump_service_queue(Arc::clone(&host_dyn), "sub_1")
        .await;
    for _ in 0..50 {
        if worker.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settle().await;
    let taken = Lease {
        claimed_by: "other-host".to_owned(),
        lease_until_ms: host.now_ms() + LEASE_MS,
    };
    store::update_service_queue(&*host_dyn, "sub_1", |q| q.rows[0].lease = taken.clone())
        .await
        .unwrap();
    let session_id = worker.lock().unwrap().clone().unwrap();
    engine
        .on_session_turn_settled(
            &*host_dyn,
            TurnSettledEvent {
                room_id: "room_1".to_owned(),
                session_id,
                turn_id: "t1".to_owned(),
                outcome: dyna_room::types::TurnOutcome::Completed,
                continuation_committed: false,
                final_text: "done".to_owned(),
                error: String::new(),
                usage: Default::default(),
            },
        )
        .await;
    settle().await;
    let rows = queue_rows(&host).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].lease.claimed_by, "other-host");
    let run = store::get_run(&*host_dyn, &run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.served.handled, 0);
    assert_eq!(run.served.failed, 0);
    engine.cancel_all();
    settle().await;
}

#[tokio::test]
async fn wfq_independent_consumer_concurrent_pump_and_consume_retry() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let tx_id = "org/repo:pr.opened:7:2026-12-06T00:00:00Z@sha7";
    let rec = store::WfqEventRecord {
        key: "pr".to_owned(),
        event: json!({ "event_id": tx_id, "type": "pr.opened" }),
        latest: false,
        created_at_ms: 1_000,
        expires_at_ms: 1_000 + store::SINK_TTL_MS,
    };

    store::put_wfq_event(&*host_dyn, "sub_1", tx_id, &rec)
        .await
        .unwrap();
    store::put_wfq_event(&*host_dyn, "sub_1", tx_id, &rec)
        .await
        .unwrap();
    tokio::join!(
        engine.pump_service_queue(Arc::clone(&host_dyn), "sub_1"),
        engine.pump_service_queue(Arc::clone(&host_dyn), "sub_1"),
    );
    assert_eq!(queue_rows(&host).await.len(), 1);

    let _ = call_api(
        &engine,
        &host,
        "on_subscription_event",
        json!({
            "subscription_id": "sub_1",
            "room_id": "room_1",
            "key": "pr",
            "event": { "event_id": tx_id, "type": "pr.opened", "expires_at_ms": 1_000 + store::SINK_TTL_MS },
            "latest": false,
            "deliver_owner": "dyna.workflows"
        }),
    )
    .await
    .unwrap();
    assert_eq!(queue_rows(&host).await.len(), 1);
}
