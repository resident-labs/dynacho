use tokio::sync::{Notify, mpsc};
use tokio::time::{sleep, timeout};

use super::*;

#[path = "profiles/acp.rs"]
mod acp;

const ROOMS: &str = "service.dyna_rooms";
const LIMIT: Duration = Duration::from_secs(20);
const NESTED: &str = "Nested history returned the Rooms prompt.";
const NORMAL: &str = "The ordinary tools are available.";
const FINISHED: &str = "The admitted script finished.";
const UNLISTED_POST: &str = "The unlisted direct post must never be delivered.";
const HISTORY_SCRIPT: &str = r#"
const page = await tools.history({action: 'list', after_seq: 0, seq: null, offset: null});
const message = JSON.parse(page.output).items.find(item => item.kind === 'user_message');
const read = await tools.history({action: 'read', after_seq: null, seq: message.seq, offset: 0});
if (!read.ok || !JSON.parse(read.output).text.includes('Read this input from the boxed history fixture.')) {
  throw new Error('Nested history did not return the Rooms prompt.');
}
return 'Nested history returned the Rooms prompt.';
"#;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy)]
enum Case {
    Resume,
    Reject,
    Normal,
    BoxLostAtSecondDispatch,
    LegacyDefaultAccount,
}

pub(super) struct Control {
    case: Case,
    pub(super) bridge: bool,
    has_box: bool,
    pub(super) fake_cli: Option<&'static str>,
    pub(super) ensures: AtomicUsize,
    first_model: Notify,
    release_model: Notify,
    settled: mpsc::UnboundedSender<Value>,
}

impl Control {
    pub(super) async fn seed_storage(&self, path: &Path) -> Result<(), KernelError> {
        if matches!(self.case, Case::LegacyDefaultAccount) {
            acp::seed_legacy_default_account(path).await?;
        }
        Ok(())
    }

    pub(super) fn ensure_has_box(&self) -> bool {
        let call = self.ensures.fetch_add(1, Ordering::SeqCst);
        self.has_box && (!matches!(self.case, Case::BoxLostAtSecondDispatch) || call < 3)
    }

    pub(super) async fn complete(
        &self,
        req: CompleteReq,
        call: usize,
    ) -> Result<Payload, KernelError> {
        assert_eq!(req.config.provider, "boxed-fixture");
        assert_eq!(req.config.model, "mock");
        assert_eq!(req.config.account_id.as_deref(), Some("boxed-account"));
        assert!(req.stream_session_id.is_some());
        if call == 0 {
            assert_eq!(self.ensures.load(Ordering::SeqCst), 1);
        }
        match (self.case, call) {
            (Case::Resume, 0) => {
                assert_only_code(&req);
                self.first_model.notify_one();
                self.release_model.notified().await;
                emit_tools([(
                    "code_exec",
                    json!({"code": HISTORY_SCRIPT, "description": "Read nested history"}),
                )])
            }
            (Case::Resume, 1) => {
                assert_only_code(&req);
                assert!(req.messages.iter().any(|msg| msg.content.contains(NESTED)));
                answer(FINISHED)
            }
            (Case::Reject, 0) => {
                assert_only_code(&req);
                emit_tools([
                    (
                        "code_exec",
                        json!({"code": "return 42;", "description": "Must not start"}),
                    ),
                    ("post", json!({"text": UNLISTED_POST, "end_turn": false})),
                ])
            }
            (Case::Normal, 0) | (Case::Resume, 2) => {
                for name in ["code_exec", "history", "post"] {
                    assert!(
                        req.tools.iter().any(|tool| tool.name == name),
                        "missing {name}"
                    );
                }
                let code = req
                    .tools
                    .iter()
                    .find(|tool| tool.name == "code_exec")
                    .unwrap();
                assert_linux_languages(&code.parameters);
                answer(NORMAL)
            }
            _ => Err(fixture_error("unexpected profile fixture completion")),
        }
    }

    pub(super) fn on_settled(&self, event: Value) {
        let _ = self.settled.send(event);
    }
}

fn assert_only_code(req: &CompleteReq) {
    assert_eq!(req.tools.len(), 1);
    let tool = &req.tools[0];
    assert_eq!(tool.name, "code_exec");
    assert_linux_languages(&tool.parameters);
    assert!(tool.description.contains("- history:"));
    assert!(tool.description.contains("tools.describe"));
    assert!(
        !req.messages.iter().any(|message| {
            message.role == "system" && message.content.contains("tools.describe")
        })
    );
}

fn assert_linux_languages(schema: &Value) {
    assert_eq!(
        schema["required"],
        json!(["code", "description", "language"])
    );
    assert_eq!(
        schema["properties"]["language"]["enum"],
        json!(["js", "sh"])
    );
}

fn emit_tools<const N: usize>(calls: [(&str, Value); N]) -> Result<Payload, KernelError> {
    Payload::json(&CompleteRes {
        content: String::new(),
        tool_calls: calls
            .into_iter()
            .map(|(name, arguments)| ToolCall {
                id: format!("profile-fixture-{name}"),
                name: name.to_owned(),
                arguments: arguments.to_string(),
            })
            .collect(),
        finish_reason: "tool_calls".to_owned(),
        usage: None,
    })
}

fn answer(text: &str) -> Result<Payload, KernelError> {
    Payload::json(&CompleteRes {
        content: text.to_owned(),
        tool_calls: Vec::new(),
        finish_reason: "stop".to_owned(),
        usage: None,
    })
}

async fn mount_case(
    case: Case,
    bridge: bool,
    has_box: bool,
    fake_cli: Option<&'static str>,
) -> TestResult<(Mounted, mpsc::UnboundedReceiver<Value>)> {
    let (settled, rx) = mpsc::unbounded_channel();
    let control = Control {
        case,
        bridge,
        has_box,
        fake_cli,
        ensures: AtomicUsize::new(0),
        first_model: Notify::new(),
        release_model: Notify::new(),
        settled,
    };
    let mounted = mount_fixture(HISTORY_SCRIPT, None, Some(control)).await?;
    Ok((mounted, rx))
}

async fn configure(mounted: &Mounted, enabled: bool) -> TestResult {
    let _: Value = call(
        &mounted.host.kernel,
        dyna_profiles::SERVICE,
        "execute_approved",
        json!({
            "kind": "profiles.edit", "requested_by": "dyna.profiles",
            "args": {"action": "update", "profile": {
                "name": "boxed", "provider": "boxed-fixture", "model": "mock", "codemode_only": enabled
            }}
        }),
    )
    .await?;
    Ok(())
}

async fn post(mounted: &Mounted, session: &str, text: &str) -> TestResult {
    let _: Value = call(
        &mounted.host.kernel,
        ROOMS,
        "owner_dm",
        json!({"room_id": mounted.room_id, "session_id": session, "text": text}),
    )
    .await?;
    Ok(())
}

async fn settle(rx: &mut mpsc::UnboundedReceiver<Value>, session: &str) -> TestResult<Value> {
    timeout(LIMIT, async {
        while let Some(event) = rx.recv().await {
            if event["session_id"] == session {
                return Ok(event);
            }
        }
        Err("missing room settlement".into())
    })
    .await?
}

async fn feed(mounted: &Mounted) -> TestResult<Vec<Value>> {
    Ok(call(
        &mounted.host.kernel,
        ROOMS,
        "read_feed",
        json!({"room_id": mounted.room_id}),
    )
    .await?)
}

async fn sliced_child(mounted: &Mounted) -> TestResult<String> {
    let created: Value = call(
        &mounted.host.kernel,
        ROOMS,
        "owner_start_session",
        json!({
            "room_id": mounted.room_id, "name": "sliced", "parent": mounted.session_id,
            "profile": "boxed", "runtime": RUNTIME, "step_budget": 1
        }),
    )
    .await?;
    Ok(created["session"]["id"]
        .as_str()
        .ok_or("missing sliced child ID")?
        .to_owned())
}

async fn pause(mounted: &Mounted, paused: bool) -> TestResult {
    let _: Value = call(
        &mounted.host.kernel,
        ROOMS,
        "owner_set_paused",
        json!({"room_id": mounted.room_id, "paused": paused}),
    )
    .await?;
    Ok(())
}

async fn parked_turn(mounted: &Mounted, session: &str) -> TestResult<Value> {
    timeout(LIMIT, async {
        loop {
            let row: KvGetRes = call(
                &mounted.host.kernel,
                services::STORAGE,
                "kv_get",
                json!({"namespace": "dyna_rooms_sess", "key": format!("sess:{session}")}),
            )
            .await?;
            if let Some(row) = row.value
                && row["active_turn"]["parked"] == true
            {
                return Ok(row["active_turn"]["turn_id"].clone());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn native_codemode_profile_is_pinned_until_the_next_rooms_turn() -> TestResult {
    let (mounted, mut rx) = mount_case(Case::Resume, true, true, None).await?;
    configure(&mounted, true).await?;
    let session = sliced_child(&mounted).await?;
    post(&mounted, &session, PROMPT).await?;
    let control = mounted
        .fixture
        .profile
        .as_ref()
        .ok_or("missing profile control")?;
    timeout(LIMIT, control.first_model.notified()).await?;
    pause(&mounted, true).await?;
    control.release_model.notify_one();
    let turn_id = parked_turn(&mounted, &session).await?;
    assert_eq!(mounted.fixture.model_calls.load(Ordering::SeqCst), 1);
    assert!(mounted.fixture.job_id.get().is_none());

    configure(&mounted, false).await?;
    pause(&mounted, false).await?;
    let resumed = settle(&mut rx, &session).await?;
    assert_eq!(resumed["turn_id"], turn_id);
    assert_eq!(resumed["outcome"], "completed", "{resumed}");
    assert_eq!(resumed["final_text"], FINISHED);
    assert!(mounted.fixture.bearer.get().is_some());

    let ensures = control.ensures.load(Ordering::SeqCst);
    post(&mounted, &session, "Now use the updated profile.").await?;
    let next = settle(&mut rx, &session).await?;
    assert_ne!(next["turn_id"], turn_id);
    assert_eq!(control.ensures.load(Ordering::SeqCst), ensures + 1);
    assert_eq!(next["outcome"], "completed", "{next}");
    assert_eq!(next["final_text"], NORMAL);
    assert_eq!(mounted.fixture.model_calls.load(Ordering::SeqCst), 3);
    mounted.host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn native_codemode_profile_rejects_the_entire_mixed_tool_batch() -> TestResult {
    let (mounted, mut rx) = mount_case(Case::Reject, true, true, None).await?;
    configure(&mounted, true).await?;
    post(
        &mounted,
        &mounted.session_id,
        "Only call the declared tool.",
    )
    .await?;
    let event = settle(&mut rx, &mounted.session_id).await?;
    assert_eq!(event["outcome"], "failed", "{event}");
    assert!(
        event["error"].as_str().is_some_and(|message| {
            message.contains("The model requested a tool that was not declared for this turn.")
        }),
        "{event}"
    );
    assert_eq!(mounted.fixture.model_calls.load(Ordering::SeqCst), 1);
    let jobs: nacho_contracts::storage::KvListRes = call(
        &mounted.host.kernel,
        services::STORAGE,
        "kv_list",
        json!({"namespace": NAMESPACE, "prefix": dyna_jobs::manifest::JOB_PREFIX}),
    )
    .await?;
    assert!(jobs.entries.is_empty());
    assert!(
        !feed(&mounted)
            .await?
            .iter()
            .any(|entry| entry["post"]["text"] == UNLISTED_POST)
    );
    mounted.host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn native_codemode_profile_keeps_ordinary_tools_when_disabled_or_boxed_tools_unavailable()
-> TestResult {
    for (requested, bridge, has_box) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let (mounted, mut rx) = mount_case(Case::Normal, bridge, has_box, None).await?;
        if requested {
            configure(&mounted, true).await?;
        }
        post(&mounted, &mounted.session_id, "Use the default tools.").await?;
        let event = settle(&mut rx, &mounted.session_id).await?;
        assert_eq!(event["outcome"], "completed", "{event}");
        assert_eq!(event["final_text"], NORMAL);
        let control = mounted
            .fixture
            .profile
            .as_ref()
            .ok_or("missing profile control")?;
        assert_eq!(control.ensures.load(Ordering::SeqCst), 1);
        assert!(mounted.fixture.job_id.get().is_none());
        assert!(
            feed(&mounted).await?.iter().all(|entry| {
                entry["from"]["kind"] != "engine" && entry["notice_kind"].is_null()
            })
        );
        mounted.host.shutdown().await;
    }
    Ok(())
}
