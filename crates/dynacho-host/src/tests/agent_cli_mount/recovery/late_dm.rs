use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use dyna_accounts_contracts::{REGISTER_PROVIDER, REPORT_OUTCOME};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::runtime::{
    METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_LIST_TOOLS, SandboxEnsureReq, SandboxEnsureRes,
};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::*;

const FIXTURE: &str = "test.cli-switch-late-dm";
const API: &str = "service.test_cli_switch_api";
const SANDBOX: &str = "service.test_cli_switch_sandbox";
const RUNTIME: &str = "cli-switch-sandbox";
const OTHER: &str = "cli-switch-account-b";
const API_ACCOUNT: &str = "cli-switch-api-account";
const SWITCH_REQUEST: &str = "Begin the switch with marker Spruce-21.";
const LATE_DM: &str = "Late DM marker Larch-71.";
const API_REQUEST: &str = "Run the API turn with marker Ash-93.";
const API_ANSWER: &str = "The mock API turn finished.";
const SWITCH_NOTICE: &str = "Starting a fresh conversation on another account.";

#[derive(Default)]
struct Fixture {
    hold_next_ensure: AtomicBool,
    claimed: Notify,
    release: Notify,
    completions: Mutex<Vec<CompleteReq>>,
}

impl PluginInstance for Fixture {
    fn describe(&self) -> Manifest {
        Manifest {
            id: FIXTURE.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![API.to_owned(), SANDBOX.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(API)?;
            ctx.provide_service(SANDBOX)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match (service, method) {
                (SANDBOX, METHOD_SANDBOX_ENSURE) => {
                    let req: SandboxEnsureReq = input.parse_json()?;
                    if self.hold_next_ensure.swap(false, Ordering::SeqCst) {
                        self.claimed.notify_one();
                        timeout(Duration::from_secs(15), self.release.notified())
                            .await
                            .expect("test did not release the pre-admission workspace gate");
                    }
                    Payload::json(&SandboxEnsureRes {
                        session_id: req.session_id,
                        runtime_id: RUNTIME.to_owned(),
                        ready: true,
                        instance_id: None,
                        detail: None,
                    })
                }
                (SANDBOX, METHOD_SANDBOX_LIST_TOOLS) => Payload::json(&json!({"tools": []})),
                (API, "complete") => {
                    self.completions.lock().unwrap().push(input.parse_json()?);
                    Payload::json(&CompleteRes {
                        content: API_ANSWER.to_owned(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".to_owned(),
                        usage: None,
                    })
                }
                _ => panic!("unexpected fixture call {service}/{method}"),
            }
        })
    }
}

#[tokio::test]
async fn late_dm_during_cli_admission_switch_reaches_b_once_and_does_not_steer_api() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_cli(dir.path(), CLI).await;
    let kernel = &host.kernel;
    let fixture = Arc::new(Fixture::default());
    let room = setup(&host, fixture.clone()).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let sid = room["root_session"]["id"].as_str().unwrap();
    let mut settled = subscribe_settlements(&host).await;

    post(kernel, room_id, HISTORY_INPUT).await;
    let first = next_settle(&mut settled).await;
    assert_eq!(first["final_text"], HISTORY_ANSWER, "{first}");
    assert_owner(kernel, sid, ACCOUNT).await;
    limit_original(&host, sid).await;

    fixture.hold_next_ensure.store(true, Ordering::SeqCst);
    post(kernel, room_id, SWITCH_REQUEST).await;
    timeout(Duration::from_secs(15), fixture.claimed.notified())
        .await
        .expect("Rooms did not claim the turn before account admission");
    call(
        kernel,
        ROOMS,
        "owner_dm",
        json!({"room_id": room_id, "session_id": sid, "text": LATE_DM}),
    )
    .await;
    fixture.release.notify_one();
    let refused = next_settle(&mut settled).await;
    assert_eq!(refused["session_id"], sid);
    assert_eq!(refused["outcome"], "failed", "{refused}");
    let switched = next_settle(&mut settled).await;
    assert_eq!(switched["session_id"], sid);
    assert_ne!(switched["turn_id"], refused["turn_id"]);
    assert_eq!(switched["final_text"], RECOVERED_ANSWER, "{switched}");
    assert_owner(kernel, sid, OTHER).await;
    assert_cli_wire(dir.path());
    assert_switch_history(kernel, sid).await;
    assert_eq!(refused["error"], SWITCH_NOTICE);

    call(
        kernel,
        ROOMS,
        "owner_set_profile",
        json!({"room_id": room_id, "session_id": sid, "profile": "late-dm-api"}),
    )
    .await;
    post(kernel, room_id, API_REQUEST).await;
    let done = next_settle(&mut settled).await;
    assert_eq!(done["final_text"], API_ANSWER, "{done}");
    assert_api_wire(&fixture, sid);
    assert_cli_wire(dir.path());
    assert!(settled.try_recv().is_err());
    host.shutdown().await;
}

async fn setup(host: &DynachoHost, fixture: Arc<Fixture>) -> Value {
    let kernel = &host.kernel;
    kernel
        .register_plugin(fixture, Payload::empty())
        .await
        .unwrap();
    call(
        kernel,
        services::RUNTIMES,
        "register",
        json!({"target": {
            "id": RUNTIME, "plugin_id": FIXTURE, "service": SANDBOX, "label": "Fixture sandbox",
            "icon": "", "description": "Mock pre-admission workspace", "readiness": "ready"
        }}),
    )
    .await;
    register_provider(
        kernel,
        json!({
            "id": "mock", "name": "Mock", "icon": "", "service": API
        }),
    )
    .await;
    upsert_account(host, ACCOUNT, PROVIDER).await;
    upsert_account(host, API_ACCOUNT, "mock").await;
    for (name, provider, model) in [
        ("late-dm-cli", PROVIDER, OLD_MODEL),
        ("late-dm-api", "mock", "mock"),
    ] {
        call(
            kernel,
            dyna_profiles::SERVICE,
            "create",
            json!({
                "profile": {"name": name, "provider": provider, "model": model}
            }),
        )
        .await;
    }
    call(
        kernel,
        ROOMS,
        "create_room",
        json!({
            "name": "Late DM fixture", "runtime": RUNTIME, "root_profile": "late-dm-cli"
        }),
    )
    .await
}

async fn register_provider(kernel: &Kernel, provider: Value) {
    kernel
        .call_service(
            ACCOUNTS_SERVICE,
            REGISTER_PROVIDER,
            Payload::json(&json!({
                "plugin_id": FIXTURE, "provider": provider
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

async fn limit_original(host: &DynachoHost, sid: &str) {
    upsert_account(host, OTHER, PROVIDER).await;
    let outcome = call(
        &host.kernel,
        ACCOUNTS_SERVICE,
        REPORT_OUTCOME,
        json!({
            "provider_id": PROVIDER, "account_id": ACCOUNT, "model": OLD_MODEL,
            "session_id": sid, "continuing": false,
            "outcome": {"kind": "quota_refusal", "retry_after_secs": 3600, "model_scoped": false}
        }),
    )
    .await;
    assert_eq!(outcome["kind"], "ok", "{outcome}");
}

async fn assert_owner(kernel: &Kernel, sid: &str, account: &str) {
    let binding = call(
        kernel,
        dyna_acp_providers::SERVICE,
        SESSION_BINDING,
        json!({
            "session_id": sid
        }),
    )
    .await;
    assert_eq!(binding["owner"]["account_id"], account, "{binding}");
}

async fn assert_switch_history(kernel: &Kernel, sid: &str) {
    let page = read_history(
        kernel,
        sid,
        json!({"action": "list", "after_seq": 0, "seq": null, "offset": null}),
    )
    .await;
    let errors: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "error")
        .collect();
    let [error] = errors.as_slice() else {
        panic!("expected one account switch error: {page}");
    };
    let item = read_history(
        kernel,
        sid,
        json!({"action": "read", "after_seq": null, "seq": error["seq"], "offset": 0}),
    )
    .await;
    assert!(!item.to_string().contains(ACCOUNT), "{item}");
    assert_eq!(item["text"], SWITCH_NOTICE);
}

fn assert_cli_wire(dir: &Path) {
    let frames = wire_requests(dir);
    let [original, replacement] = two_wire_prompts(&frames);
    assert_eq!(original["params"]["sessionId"], "original");
    assert!(!prompt_text(original).contains(LATE_DM));
    assert_eq!(replacement["params"]["sessionId"], "fresh");
    assert!(!replacement.to_string().contains(ACCOUNT), "{replacement}");
    let (history, input) = handoff_parts(replacement);
    assert!(history.contains(HISTORY_INPUT));
    assert!(history.contains(SWITCH_NOTICE), "{history}");
    assert!(!history.contains(LATE_DM), "{history}");
    assert_eq!(input.matches(SWITCH_REQUEST).count(), 1, "{input}");
    assert_eq!(input.matches(LATE_DM).count(), 1, "{input}");
    assert!(
        input.contains(&format!(
            "in your DM. Your final response goes to the owner in your DM.\n\n{LATE_DM}"
        )),
        "{input}"
    );
    assert!(frames.iter().all(|f| f["method"] != "session/steer"));
}

fn assert_api_wire(fixture: &Fixture, sid: &str) {
    let requests = fixture.completions.lock().unwrap();
    let [req] = requests.as_slice() else {
        panic!(
            "expected a single mock API completion, got {}",
            requests.len()
        );
    };
    assert_eq!(req.stream_session_id.as_deref(), Some(sid));
    assert_eq!(req.config.account_id.as_deref(), Some(API_ACCOUNT));
    let wire = serde_json::to_string(req).unwrap();
    assert!(!wire.contains(ACCOUNT), "{wire}");
    let mut current = 0;
    for message in req.messages.iter().filter(|m| m.role == "user") {
        let input = if message.content.starts_with("Provider context handoff.") {
            message
                .content
                .rsplit_once("\n\nUser message:\n")
                .unwrap()
                .1
        } else {
            &message.content
        };
        assert!(
            !input.contains(LATE_DM),
            "replayed late DM as input: {input}"
        );
        current += input.matches(API_REQUEST).count();
    }
    assert_eq!(current, 1);
}
