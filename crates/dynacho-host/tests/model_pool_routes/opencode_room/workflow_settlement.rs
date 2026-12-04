use nacho_kernel::{BoxFuture, Context, Manifest, PluginInstance};

use super::*;

const WORKFLOWS: &str = "service.dyna_workflows";
const SETTLED: &str = dyna_rooms::TOPIC_SESSION_TURN_SETTLED;
const BRIEF: &str = "Workflow worker request with marker Birch-62.";
const B_RESULT: &str = r#"{"answer":"from account B"}"#;
const SCHEMA_NUDGE: &str = "You ended without returning a valid JSON result matching the schema";
const WAKE_FIRST: &str = "Please read the queued schema feedback (Cedar-15).";
const WAKE_SECOND: &str = "Please read the queued schema feedback (Hazel-37).";

#[tokio::test]
async fn workflow_worker_waits_through_committed_quota_continuation() {
    let (mut worker, first) = Worker::start(Reply::Controlled, true).await;
    let account_a = authorization(&first).to_owned();
    let account_b = KEYS
        .into_iter()
        .map(|key| format!("Bearer {key}"))
        .find(|auth| *auth != account_a)
        .unwrap();
    answer(
        first,
        ControlledReply::Complete("First invalid answer from A"),
    );
    let initial = worker.settlement("completed").await;

    let (first_nudge, refused) = worker.wake_for_nudge(0, WAKE_FIRST).await;
    assert_eq!(authorization(&refused), account_a);
    answer(refused, ControlledReply::QuotaRefusal);
    let intermediate = worker.settlement("failed").await;
    assert_eq!(
        intermediate["continuation_committed"], true,
        "{intermediate}"
    );
    assert!(intermediate["error"].as_str().unwrap().contains("HTTP 429"));
    assert_ne!(intermediate["turn_id"], initial["turn_id"]);

    let continuation = worker.request().await;
    assert_eq!(authorization(&continuation), account_b);
    assert!(
        continuation
            .req
            .to_string()
            .contains("Continue where you left off.")
    );
    worker.assert_running().await;
    answer(
        continuation,
        ControlledReply::Complete("Second invalid answer from B"),
    );
    let continued = worker.settlement("completed").await;
    assert_ne!(continued["turn_id"], intermediate["turn_id"]);

    let (_, final_request) = worker.wake_for_nudge(first_nudge, WAKE_SECOND).await;
    assert_eq!(authorization(&final_request), account_b);
    worker.assert_running().await;
    answer(final_request, ControlledReply::Complete(B_RESULT));
    let terminal = worker.settlement("completed").await;
    assert_ne!(terminal["turn_id"], continued["turn_id"]);
    assert_eq!(terminal["final_text"], B_RESULT);
    worker.assert_done().await;
    worker.shutdown().await;
}

#[tokio::test]
async fn owner_stop_ends_workflow_worker_as_stopped_without_a_room_reply() {
    let (mut worker, first) = Worker::start(Reply::HoldDraft, false).await;
    timeout(LIMIT, wait_for_draft(worker.kernel(), &worker.id))
        .await
        .unwrap();
    let before = worker.room_replies().await;
    assert!(before.is_empty(), "{before:?}");
    let _: Value = call(
        worker.kernel(),
        services::RUNTIMES,
        "cancel_turn",
        json!({
            "session_id": worker.id
        }),
    )
    .await;
    timeout(LIMIT, first.held.unwrap().closed()).await.unwrap();

    let stopped = worker.settlement("stopped").await;
    assert_ne!(stopped["continuation_committed"], true);
    worker.assert_stopped().await;
    assert_eq!(worker.room_replies().await, before);
    worker.shutdown().await;
}

struct Worker {
    upstream: RoomHost,
    settled: mpsc::UnboundedReceiver<Value>,
    room_id: String,
    run_id: String,
    id: String,
}

impl Worker {
    async fn start(reply: Reply, schema: bool) -> (Self, Received) {
        let upstream = RoomHost::boot(reply).await;
        let kernel = &upstream.host.kernel;
        let (root, _) = room(kernel).await;
        let room: Value = call(
            kernel,
            ROOMS,
            "get_session_room",
            json!({"session_id": root}),
        )
        .await;
        let room_id = room["room_id"].as_str().unwrap().to_owned();
        let (tx, settled) = mpsc::unbounded_channel();
        kernel
            .register_plugin(Arc::new(Settlements(tx)), Payload::empty())
            .await
            .unwrap();
        let run: Value = call(
            kernel,
            WORKFLOWS,
            "run",
            json!({
                "room_id": room_id, "script": script(schema)
            }),
        )
        .await;
        let mut worker = Self {
            upstream,
            settled,
            room_id,
            run_id: run["run"]["id"].as_str().unwrap().to_owned(),
            id: String::new(),
        };
        let first = recv_request(&mut worker.upstream.requests).await;
        let status = worker
            .wait_for_status(|status| status["steps"][0]["worker_session_id"].is_string())
            .await;
        assert_eq!(status["steps"][0]["kind"], "agent");
        assert_eq!(status["steps"][0]["state"], "running");
        worker.id = status["steps"][0]["worker_session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        worker.assert_request(&first);
        assert!(first.req.to_string().contains(BRIEF));
        (worker, first)
    }

    fn kernel(&self) -> &Kernel {
        &self.upstream.host.kernel
    }

    async fn request(&mut self) -> Received {
        let request = recv_request(&mut self.upstream.requests).await;
        self.assert_request(&request);
        request
    }

    fn assert_request(&self, wire: &Received) {
        assert_eq!(
            wire.headers["x-opencode-session"].to_str().unwrap(),
            self.id
        );
        assert_eq!(wire.req["model"], MODEL);
    }

    async fn settlement(&mut self, outcome: &str) -> Value {
        let event = timeout(LIMIT, self.settled.recv())
            .await
            .unwrap_or_else(|_| panic!("worker {} did not settle as {outcome}", self.id))
            .unwrap();
        assert_eq!(event["room_id"], self.room_id);
        assert_eq!(event["session_id"], self.id);
        assert_eq!(event["outcome"], outcome, "{event}");
        event
    }

    async fn status(&self) -> Value {
        call(
            self.kernel(),
            WORKFLOWS,
            "status",
            json!({"run_id": self.run_id}),
        )
        .await
    }

    async fn wait_for_status(&self, ready: impl Fn(&Value) -> bool) -> Value {
        timeout(LIMIT, async {
            let mut tick = interval(Duration::from_millis(10));
            loop {
                tick.tick().await;
                let status = self.status().await;
                if ready(&status) {
                    return status;
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "workflow {} did not reach the requested status",
                self.run_id
            )
        })
    }

    async fn assert_running(&self) {
        let status = self.status().await;
        assert_eq!(status["run"]["state"], "running", "{status}");
        assert_eq!(status["steps"][0]["state"], "running", "{status}");
        self.assert_room_state("open").await;
    }

    async fn assert_room_state(&self, state: &str) {
        let record: Value = call(
            self.kernel(),
            ROOMS,
            "get_session",
            json!({"session_id": self.id}),
        )
        .await;
        assert_eq!(record["state"], state, "{record}");
    }

    async fn assert_done(&self) {
        let status = self
            .wait_for_status(|state| state["run"]["state"] != "running")
            .await;
        assert_eq!(status["run"]["state"], "done", "{status}");
        assert_eq!(status["steps"][0]["state"], "done", "{status}");
        for result in [&status["run"]["result"], &status["steps"][0]["result"]] {
            assert_eq!(
                serde_json::from_str::<Value>(result.as_str().unwrap()).unwrap(),
                json!({"answer": "from account B"})
            );
        }
    }

    async fn assert_stopped(&self) {
        let status = self
            .wait_for_status(|state| state["run"]["state"] != "running")
            .await;
        assert_ne!(status["run"]["state"], "done", "{status}");
        assert_eq!(status["steps"][0]["state"], "stopped", "{status}");
        assert!(
            status["steps"][0]["result"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
        );
    }

    async fn wait_for_nudge(&self, after_seq: u64) -> Value {
        timeout(LIMIT, async {
            let mut tick = interval(Duration::from_millis(10));
            loop {
                tick.tick().await;
                if let Some(nudge) = self.read_feed(after_seq).await.into_iter().find(|entry| {
                    entry["from"]["kind"] == "engine"
                        && entry["post"]["text"]
                            .as_str()
                            .is_some_and(|text| text.starts_with(SCHEMA_NUDGE))
                        && entry["deliveries"].as_array().is_some_and(|deliveries| {
                            deliveries.iter().any(|delivery| {
                                delivery["to"]["session"] == self.id && delivery["wake"] == true
                            })
                        })
                }) {
                    return nudge;
                }
            }
        })
        .await
        .expect("workflow did not post the next schema nudge to its worker")
    }

    async fn wake_for_nudge(&mut self, after_seq: u64, marker: &str) -> (u64, Received) {
        let nudge = self.wait_for_nudge(after_seq).await;
        let _: Value = call(
            self.kernel(),
            ROOMS,
            "owner_dm",
            json!({
                "room_id": self.room_id, "session_id": self.id, "text": marker
            }),
        )
        .await;
        let wire = self.request().await;
        let text = nudge["post"]["text"].as_str().unwrap();
        assert!(
            wire.req["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|prompt| prompt.contains(text) && prompt.contains(marker))
                }),
            "schema nudge was not delivered with the owner's wake: {}",
            wire.req
        );
        (nudge["seq"].as_u64().unwrap(), wire)
    }

    async fn read_feed(&self, after_seq: u64) -> Vec<Value> {
        call(
            self.kernel(),
            ROOMS,
            "read_feed",
            json!({"room_id": self.room_id, "after_seq": after_seq}),
        )
        .await
    }

    async fn room_replies(&self) -> Vec<Value> {
        self.read_feed(0)
            .await
            .into_iter()
            .filter(|entry| entry["from"]["session"] == self.id)
            .collect()
    }

    async fn shutdown(mut self) {
        self.assert_room_state("closed").await;
        assert!(self.upstream.requests.try_recv().is_err());
        assert!(self.settled.try_recv().is_err());
        self.upstream.shutdown().await;
    }
}

fn script(schema: bool) -> String {
    let opts = if schema {
        r#", { schema: { type: "object", required: ["answer"], properties: { answer: { type: "string" } } } }"#
    } else {
        ""
    };
    format!(
        "export const meta = {{ name: 'settlement', profiles: ['{PROFILE}'] }};\nreturn await agent('{BRIEF}'{opts});"
    )
}

fn authorization(wire: &Received) -> &str {
    wire.headers[header::AUTHORIZATION].to_str().unwrap()
}

fn answer(wire: Received, reply: ControlledReply) {
    assert!(
        wire.response.unwrap().send(reply).is_ok(),
        "worker dropped its blocked request"
    );
}

async fn recv_request(rx: &mut mpsc::UnboundedReceiver<Received>) -> Received {
    timeout(LIMIT, rx.recv())
        .await
        .expect("worker did not call the mock model")
        .unwrap()
}

struct Settlements(mpsc::UnboundedSender<Value>);

impl PluginInstance for Settlements {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.workflow-worker-settlement".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.subscribe(SETTLED)?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        _: &'a str,
        event: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = self.0.send(event.parse_json()?);
            Ok(())
        })
    }
}
