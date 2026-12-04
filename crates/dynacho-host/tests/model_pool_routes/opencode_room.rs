use std::convert::Infallible;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, LIST_ACCOUNTS, LIST_MODELS, ListAccountsRes, ListModelsRes, PendingSignIn,
    ROUTING_SNAPSHOT, RoutingSnapshotRes, SIGNIN_FINISH, SIGNIN_START, SignInFinishRes,
};
use dyna_proxy_providers::SERVICE_NAME;
use dynacho_host::DynachoHost;
use futures_util::stream;
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::services;
use nacho_contracts::session::GetEventsRes;
use nacho_contracts::storage::KvGetRes;
use nacho_kernel::{Kernel, KernelError, Payload};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{interval, timeout};

use super::{host_config, loopback};

const LIMIT: Duration = Duration::from_secs(10);
const PROVIDER: &str = "opencode-go";
const MODEL: &str = "glm-5.3";
const PROFILE: &str = "fixture-glm";
const ROOMS: &str = "service.dyna_rooms";
const KEYS: [&str; 2] = ["local-key-first", "local-key-second"];
const ANSWER: &str = "from local GLM";
const DRAFT: &str = "partial GLM reply";
const REFUSAL_PROMPT: &str = "Ask the local vendor to return quota refusal";

#[derive(Clone, Copy)]
enum Reply {
    Complete,
    QuotaOnFollowup,
    HoldDraft,
    HoldPartialFrame,
    HoldHeaders,
}

struct Pin {
    id: String,
    key: &'static str,
}

struct Received {
    headers: HeaderMap,
    req: Value,
    held: Option<mpsc::Sender<Bytes>>,
}

#[derive(Clone)]
struct Upstream {
    reply: Reply,
    received: mpsc::UnboundedSender<Received>,
    verifications: Arc<AtomicUsize>,
}

struct RoomHost {
    host: DynachoHost,
    requests: mpsc::UnboundedReceiver<Received>,
    verifications: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
    _data: tempfile::TempDir,
}

impl RoomHost {
    async fn boot(reply: Reply) -> Self {
        let (received, requests) = mpsc::unbounded_channel();
        let verifications = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new()
            .route("/zen/go/v1/usage", get(verify))
            .route("/inference/go/openai/v1/chat/completions", post(infer))
            .with_state(Upstream {
                reply,
                received,
                verifications: Arc::clone(&verifications),
            });
        let (base, server) = loopback(upstream).await;
        let data = tempfile::tempdir().unwrap();
        let host = DynachoHost::boot(&host_config(data.path(), base))
            .await
            .unwrap();
        let _: Value = call(
            &host.kernel,
            "service.dyna_model_usage",
            "set_settings",
            json!({ "preset": "manual" }),
        )
        .await;
        Self {
            host,
            requests,
            verifications,
            server,
            _data: data,
        }
    }

    async fn shutdown(self) {
        self.host.shutdown().await;
        self.server.abort();
    }
}

async fn verify(State(upstream): State<Upstream>, headers: HeaderMap) -> Json<Value> {
    let auth = headers[header::AUTHORIZATION].to_str().unwrap();
    assert!(KEYS.iter().any(|key| format!("Bearer {key}") == auth));
    upstream.verifications.fetch_add(1, Ordering::SeqCst);
    Json(json!({}))
}

async fn infer(
    State(upstream): State<Upstream>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> (StatusCode, [(header::HeaderName, &'static str); 1], Body) {
    if matches!(upstream.reply, Reply::QuotaOnFollowup)
        && req["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["role"] == "user" && message["content"] == REFUSAL_PROMPT)
        })
    {
        upstream
            .received
            .send(Received {
                headers,
                req,
                held: None,
            })
            .unwrap();
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(r#"{"error":{"message":"local fixture quota exhausted"}}"#),
        );
    }
    let (body, held) = match upstream.reply {
        Reply::HoldHeaders => {
            upstream
                .received
                .send(Received {
                    headers,
                    req,
                    held: None,
                })
                .unwrap();
            return pending().await;
        }
        Reply::Complete | Reply::QuotaOnFollowup => {
            let finish = json!({"choices": [{"delta": {}, "finish_reason": "stop"}]});
            (
                Body::from(format!(
                    "{}data: {finish}\n\ndata: [DONE]\n\n",
                    delta(ANSWER)
                )),
                None,
            )
        }
        Reply::HoldDraft | Reply::HoldPartialFrame => {
            let (tx, rx) = mpsc::channel(1);
            let first = match upstream.reply {
                Reply::HoldDraft => delta(DRAFT),
                _ => "data: {\"choices\":[".to_owned(),
            };
            tx.try_send(Bytes::from(first)).unwrap();
            let bytes = stream::unfold(rx, |mut rx| async move {
                rx.recv()
                    .await
                    .map(|bytes| (Ok::<_, Infallible>(bytes), rx))
            });
            (Body::from_stream(bytes), Some(tx))
        }
    };
    upstream
        .received
        .send(Received { headers, req, held })
        .unwrap();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
}

fn delta(text: &str) -> String {
    let event = json!({"choices": [{"delta": {"content": text}}]});
    format!("data: {event}\n\n")
}

async fn call<T: DeserializeOwned>(kernel: &Kernel, service: &str, method: &str, req: Value) -> T {
    kernel
        .call_service(service, method, Payload::json(&req).unwrap())
        .await
        .unwrap_or_else(|error| panic!("{service}/{method}: {error}"))
        .parse_json()
        .unwrap()
}

async fn sign_in(kernel: &Kernel, key: &str) -> String {
    let pending: PendingSignIn = call(
        kernel,
        SERVICE_NAME,
        SIGNIN_START,
        json!({"provider_id": PROVIDER}),
    )
    .await;
    let res: SignInFinishRes = call(
        kernel,
        SERVICE_NAME,
        SIGNIN_FINISH,
        json!({"attempt_id": pending.attempt_id, "input": key}),
    )
    .await;
    res.account_id
}

async fn room(kernel: &Kernel) -> (String, Pin) {
    let ids = [
        sign_in(kernel, KEYS[0]).await,
        sign_in(kernel, KEYS[1]).await,
    ];
    let listed: ListAccountsRes = call(
        kernel,
        ACCOUNTS_SERVICE,
        LIST_ACCOUNTS,
        json!({"provider_id": PROVIDER}),
    )
    .await;
    assert_eq!(listed.accounts.len(), 2);
    let id = listed.accounts[1].id.clone();
    let key = KEYS[ids.iter().position(|candidate| *candidate == id).unwrap()];
    let pin = Pin { id, key };
    let _: Value = call(
        kernel,
        dyna_profiles::SERVICE,
        "create",
        json!({
            "profile": {"name": PROFILE, "provider": PROVIDER, "model": MODEL}
        }),
    )
    .await;
    let created: Value = call(
        kernel,
        ROOMS,
        "create_room",
        json!({"name": "GLM route", "root_profile": PROFILE}),
    )
    .await;
    (
        created["root_session"]["id"].as_str().unwrap().to_owned(),
        pin,
    )
}

async fn turn(kernel: &Kernel, sid: &str, pin: &Pin) -> TurnRes {
    call(kernel, services::RUNTIMES, "run_turn", json!({
        "session_id": sid, "prompt": super::PROMPT,
        "model_config": {"provider": dyna_profiles::SERVICE, "model": PROFILE, "account_id": pin.id}
    })).await
}

fn assert_pinned_request(sent: &Received, sid: &str, pin: &Pin) {
    assert_eq!(
        sent.headers[header::AUTHORIZATION].to_str().unwrap(),
        format!("Bearer {}", pin.key)
    );
    assert_eq!(sent.headers["x-opencode-session"].to_str().unwrap(), sid);
    assert_eq!(sent.req["model"], MODEL);
    assert_eq!(sent.req["stream"], true);
    assert!(
        sent.req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == super::PROMPT })
    );
}

async fn assert_services_unmounted(kernel: &Kernel) {
    for service in [services::PROVIDERS, "service.provider.opencode-go"] {
        let err = kernel
            .call_service(service, "list_models", Payload::empty())
            .await;
        assert!(
            matches!(err, Err(KernelError::ServiceNotFound(ref id)) if id == service),
            "{err:?}"
        );
    }
}

#[tokio::test]
async fn room_glm_works_with_no_stock_provider_services() {
    let mut fixture = RoomHost::boot(Reply::Complete).await;
    let kernel = &fixture.host.kernel;
    assert_services_unmounted(kernel).await;
    let models: ListModelsRes = call(
        kernel,
        ACCOUNTS_SERVICE,
        LIST_MODELS,
        json!({"provider_id": PROVIDER}),
    )
    .await;
    assert!(models.models.iter().any(|model| model.id == MODEL));
    assert_eq!(fixture.verifications.load(Ordering::SeqCst), 0);
    assert!(fixture.requests.try_recv().is_err());
    let (sid, pin) = room(kernel).await;
    assert_eq!(fixture.verifications.load(Ordering::SeqCst), 2);
    let result = timeout(LIMIT, turn(kernel, &sid, &pin)).await.unwrap();
    assert_eq!(
        result.phase,
        LoopPhase::Completed {
            answer: ANSWER.to_owned()
        }
    );
    let sent = fixture.requests.try_recv().unwrap();
    assert_pinned_request(&sent, &sid, &pin);
    assert!(fixture.requests.try_recv().is_err());
    fixture.shutdown().await;
}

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

    let first = timeout(LIMIT, run(super::PROMPT)).await.unwrap();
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
        .find(|account| account.account_id == pin.id)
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
            .any(|account| account.account_id != pin.id && account.rank.is_some())
    );
    let switch = marker
        .value
        .expect("continuing vendor refusal should queue an Accounts switch in Rooms");
    assert_eq!(switch["provider_id"], PROVIDER);
    assert_eq!(switch["from_account_id"], pin.id);
    fixture.shutdown().await;
}

async fn wait_for_draft(kernel: &Kernel, sid: &str) {
    let mut tick = interval(Duration::from_millis(10));
    loop {
        tick.tick().await;
        let row: KvGetRes = call(
            kernel,
            services::STORAGE,
            "kv_get",
            json!({ "namespace": "loop_stream", "key": sid }),
        )
        .await;
        if row.value.as_ref().and_then(Value::as_str) == Some(DRAFT) {
            return;
        }
    }
}

async fn stop(
    kernel: &Kernel,
    requests: &mut mpsc::UnboundedReceiver<Received>,
    sid: &str,
    pin: &Pin,
    reply: Reply,
) {
    let sent = requests.recv().await.unwrap();
    assert_pinned_request(&sent, sid, pin);
    if matches!(reply, Reply::HoldDraft) {
        wait_for_draft(kernel, sid).await;
    }
    let _: Value = call(
        kernel,
        services::RUNTIMES,
        "cancel_turn",
        json!({ "session_id": sid }),
    )
    .await;
    if !matches!(reply, Reply::HoldHeaders) {
        sent.held.unwrap().closed().await;
    }
}

async fn assert_cancelled(
    kernel: &Kernel,
    sid: &str,
    result: &TurnRes,
    expected_text: Option<&str>,
) {
    assert_eq!(
        result.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    let events: GetEventsRes = call(
        kernel,
        services::SESSION,
        "get_events",
        json!({ "session_id": sid }),
    )
    .await;
    let cancelled: Vec<_> = events
        .events
        .iter()
        .filter(|event| event.kind == "cancelled")
        .collect();
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0].payload["turn_id"], result.turn_id);
    let messages: Vec<_> = events
        .events
        .iter()
        .filter(|event| event.kind == "assistant_message")
        .map(|event| event.payload["content"].as_str().unwrap())
        .collect();
    assert_eq!(messages, expected_text.into_iter().collect::<Vec<_>>());
    assert!(
        events
            .events
            .iter()
            .all(|event| !matches!(event.kind.as_str(), "error" | "tool_call"))
    );
}

async fn assert_account_ready(kernel: &Kernel, pin: &str) {
    let routing: RoutingSnapshotRes = call(
        kernel,
        ACCOUNTS_SERVICE,
        ROUTING_SNAPSHOT,
        json!({"provider_id": PROVIDER, "model": MODEL}),
    )
    .await;
    let row = routing
        .accounts
        .iter()
        .find(|account| account.account_id == pin)
        .unwrap();
    assert!(row.rank.is_some() && row.deadline.is_none(), "{row:?}");
}

async fn check_stop(reply: Reply) {
    let mut fixture = RoomHost::boot(reply).await;
    let kernel = &fixture.host.kernel;
    let (sid, pin) = room(kernel).await;
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(
            turn(kernel, &sid, &pin),
            stop(kernel, &mut fixture.requests, &sid, &pin, reply)
        )
    })
    .await
    .expect("Stop must settle the turn without the upstream finishing its response");
    assert_cancelled(
        kernel,
        &sid,
        &result,
        matches!(reply, Reply::HoldDraft).then_some(DRAFT),
    )
    .await;
    assert_account_ready(kernel, &pin.id).await;
    assert!(fixture.requests.try_recv().is_err());
    fixture.shutdown().await;
}

#[tokio::test]
async fn room_stop_drops_an_idle_glm_stream_after_a_visible_draft() {
    check_stop(Reply::HoldDraft).await;
}

#[tokio::test]
async fn room_stop_drops_an_idle_glm_stream_before_the_first_complete_frame() {
    check_stop(Reply::HoldPartialFrame).await;
}

#[tokio::test]
async fn room_stop_drops_a_glm_request_waiting_for_response_headers() {
    check_stop(Reply::HoldHeaders).await;
}
