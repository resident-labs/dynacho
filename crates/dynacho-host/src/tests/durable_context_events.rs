use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dyna_prompt_diff::DynaPromptDiffNativePlugin;
use nacho_contracts::agent::{ClearRes, LoopPhase, SteerRes, SystemPromptPayload, TurnRes};
use nacho_contracts::compute::SessionComputeRes;
use nacho_contracts::file_store::{AttachmentRef, ResolveLocalRes};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::session::{GetEventsRes, SessionEvent, SessionMeta};
use nacho_contracts::{services, topics};
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{ACTIVITY_SENTINEL, append_activity_sentinel};

mod profiles_compaction;
pub(super) mod replay;

const SESSION: &str = "context-events";
const PROVIDER: &str = "service.test_context_events_provider";
const OLD: &str = "Use the old instructions.";
const NEW: &str = "Use the new instructions.";
const DIFF: &str = "[System context updated]\n@@ -1,1 +1,1 @@\n-Use the old instructions.\n+Use the new instructions.";

#[derive(Default)]
struct MockPromptProvider {
    controlled_sections: bool,
    changed: AtomicBool,
    fail_next: AtomicBool,
    requests: Mutex<Vec<CompleteReq>>,
}

impl PluginInstance for MockPromptProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.context-events-provider".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![PROVIDER.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(PROVIDER)?;
            ctx.intercept(topics::AGENT_SYSTEM_PROMPT, 50)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            assert_eq!(topic, topics::AGENT_SYSTEM_PROMPT);
            let mut prompt: SystemPromptPayload = input.parse_json()?;
            let changed = self.changed.load(Ordering::Relaxed);
            prompt.base = if changed { NEW } else { OLD }.to_owned();
            if self.controlled_sections {
                replay::set_sections(&mut prompt, changed);
            }
            Ok(InterceptOutcome::Pass(Payload::json(&prompt)?))
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!((service, method), (PROVIDER, "complete"));
            self.requests.lock().unwrap().push(input.parse_json()?);
            if self.fail_next.swap(false, Ordering::Relaxed) {
                return Err(KernelError::plugin(
                    "mock_failure",
                    "mock model unavailable",
                ));
            }
            Payload::json(&CompleteRes {
                content: "mock answer".to_owned(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: None,
            })
        })
    }
}

async fn boot(db: Option<&Path>, provider: &Arc<MockPromptProvider>) -> Kernel {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(db, true)
        .await
        .unwrap();
    kernel
        .register_plugin(provider.clone(), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(
            Arc::new(DynaPromptDiffNativePlugin::new()),
            Payload::empty(),
        )
        .await
        .unwrap();
    kernel
}

async fn close(kernel: Kernel) {
    for plugin in kernel.status().plugins {
        kernel.unload(&plugin.id).await.unwrap();
    }
}

async fn call<T: DeserializeOwned>(kernel: &Kernel, service: &str, method: &str, body: Value) -> T {
    kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn create_session(kernel: &Kernel) {
    let _: SessionMeta = call(
        kernel,
        services::SESSION,
        "create_session",
        json!({"id": SESSION}),
    )
    .await;
}

async fn run_turn(kernel: &Kernel, prompt: &str, step_budget: Option<u32>) -> TurnRes {
    call(
        kernel,
        services::LOOP,
        "run_turn",
        json!({
            "session_id": SESSION,
            "prompt": prompt,
            "model_config": {"provider": PROVIDER, "model": "mock"},
            "step_budget": step_budget,
        }),
    )
    .await
}

async fn resume(kernel: &Kernel) -> TurnRes {
    call(
        kernel,
        services::LOOP,
        "resume",
        json!({"session_id": SESSION}),
    )
    .await
}

async fn events(kernel: &Kernel) -> Vec<SessionEvent> {
    let page: GetEventsRes = call(
        kernel,
        services::SESSION,
        "get_events",
        json!({"session_id": SESSION}),
    )
    .await;
    page.events
}

fn kinds(events: &[SessionEvent]) -> Vec<&str> {
    events.iter().map(|event| event.kind.as_str()).collect()
}

fn assert_model_diff(request: &CompleteReq) {
    let mut messages = request.messages.iter().filter(|msg| msg.content == DIFF);
    assert_eq!(messages.next().map(|msg| msg.role.as_str()), Some("user"));
    assert!(messages.next().is_none(), "diff repeated in model history");
}

#[tokio::test]
async fn changed_prompt_persists_one_hidden_event_and_unchanged_prompt_adds_none() {
    let provider = Arc::new(MockPromptProvider::default());
    let kernel = boot(None, &provider).await;
    create_session(&kernel).await;
    let first = run_turn(&kernel, "learn the baseline", None).await;
    assert!(matches!(first.phase, LoopPhase::Completed { .. }));
    assert_eq!(
        kinds(&events(&kernel).await),
        ["user_message", "assistant_message"]
    );

    provider.changed.store(true, Ordering::Relaxed);
    let second = run_turn(&kernel, "use the update", None).await;
    let third = run_turn(&kernel, "no new update", None).await;
    assert!(matches!(second.phase, LoopPhase::Completed { .. }));
    assert!(matches!(third.phase, LoopPhase::Completed { .. }));
    let log = events(&kernel).await;
    assert_eq!(
        kinds(&log),
        [
            "user_message",
            "assistant_message",
            "user_message",
            "context_message",
            "assistant_message",
            "user_message",
            "assistant_message"
        ]
    );
    assert_eq!(log[3].payload, json!({"role": "user", "content": DIFF}));
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].messages[0].role, "system");
        assert!(requests[0].messages[0].content.starts_with(OLD));
        assert_model_diff(&requests[1]);
        assert_model_diff(&requests[2]);
    }
    close(kernel).await;
}

#[tokio::test]
async fn failed_model_call_keeps_context_event_but_resume_does_not_retry_terminal_turn() {
    let provider = Arc::new(MockPromptProvider::default());
    let kernel = boot(None, &provider).await;
    create_session(&kernel).await;
    run_turn(&kernel, "learn the baseline", None).await;

    provider.changed.store(true, Ordering::Relaxed);
    provider.fail_next.store(true, Ordering::Relaxed);
    let failed = run_turn(&kernel, "first attempt", None).await;
    assert!(
        matches!(&failed.phase, LoopPhase::Failed { error } if error.contains("mock model unavailable"))
    );
    let log = events(&kernel).await;
    assert_eq!(
        kinds(&log[2..]),
        ["user_message", "context_message", "error"]
    );
    assert_eq!(log[3].payload, json!({"role": "user", "content": DIFF}));

    let resumed = resume(&kernel).await;
    assert_eq!(resumed.turn_id, failed.turn_id);
    assert_eq!(resumed.phase, failed.phase);
    assert_eq!(resumed.steps_executed, 0);
    assert_eq!(provider.requests.lock().unwrap().len(), 2);

    let retried = run_turn(&kernel, "try again in a new turn", None).await;
    assert_ne!(retried.turn_id, failed.turn_id);
    assert!(matches!(retried.phase, LoopPhase::Completed { .. }));
    assert_eq!(
        kinds(&events(&kernel).await[5..]),
        ["user_message", "assistant_message"]
    );
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_model_diff(&requests[1]);
        assert_model_diff(&requests[2]);
    }
    close(kernel).await;
}

#[tokio::test]
async fn restart_before_model_step_preserves_diff_baseline_and_clear_keeps_event() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("nacho.sqlite");
    let provider = Arc::new(MockPromptProvider::default());
    let kernel = boot(Some(&db), &provider).await;
    create_session(&kernel).await;
    run_turn(&kernel, "learn the baseline", None).await;

    provider.changed.store(true, Ordering::Relaxed);
    let pending = run_turn(&kernel, "start without taking a model step", Some(0)).await;
    assert_eq!(pending.phase, LoopPhase::PendingModel);
    assert_eq!(pending.step, 0);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert_eq!(kinds(&events(&kernel).await[2..]), ["user_message"]);
    append_activity_sentinel(&kernel, SESSION).await;
    close(kernel).await;

    let provider = Arc::new(MockPromptProvider::default());
    provider.changed.store(true, Ordering::Relaxed);
    let kernel = boot(Some(&db), &provider).await;
    let completed = resume(&kernel).await;
    assert_eq!(completed.turn_id, pending.turn_id);
    assert!(matches!(completed.phase, LoopPhase::Completed { .. }));
    let log = events(&kernel).await;
    assert_resumed_context(&log, &provider);
    close(kernel).await;

    let kernel = boot(Some(&db), &provider).await;
    assert_eq!(resume(&kernel).await.steps_executed, 0);
    let unchanged = run_turn(&kernel, "same prompt after restart", None).await;
    assert!(matches!(unchanged.phase, LoopPhase::Completed { .. }));
    let continued_log = events(&kernel).await;
    assert_eq!(
        kinds(&continued_log[log.len()..]),
        ["user_message", "assistant_message"]
    );
    let cleared: ClearRes = call(
        &kernel,
        services::LOOP,
        "clear",
        json!({"session_id": SESSION}),
    )
    .await;
    assert!(cleared.cleared);
    assert_eq!(
        serde_json::to_value(events(&kernel).await).unwrap(),
        serde_json::to_value(&continued_log).unwrap()
    );
    let fresh = run_turn(&kernel, "start with clean history", None).await;
    assert!(matches!(fresh.phase, LoopPhase::Completed { .. }));
    assert_restarted_model_prompts(&provider.requests.lock().unwrap());
    assert_eq!(
        kinds(&events(&kernel).await[continued_log.len()..]),
        ["user_message", "assistant_message"]
    );
    close(kernel).await;
}

fn assert_restarted_model_prompts(requests: &[CompleteReq]) {
    const REPLACEMENT: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";
    let [resumed, unchanged, fresh] = requests else {
        panic!("expected resumed, unchanged and fresh model requests");
    };
    let baseline = &resumed.messages[0];
    let expected = &fresh.messages[0];
    assert_eq!(expected.role, "system");
    assert!(expected.content.starts_with(NEW));
    for request in [resumed, unchanged] {
        assert_eq!(request.messages[0].role, "system");
        assert_eq!(request.messages[0].content, baseline.content);
        let mut patches = request.messages.iter().filter_map(|msg| {
            assert!(!msg.content.starts_with(REPLACEMENT));
            let patch = msg.content.strip_prefix(replay::HEADER)?;
            assert_eq!(msg.role, "user");
            Some(patch)
        });
        let patch = patches.next().expect("missing prompt change after restart");
        assert!(patches.next().is_none(), "extra update after restart");
        assert_eq!(
            replay::apply_update(baseline.content.clone(), patch),
            expected.content
        );
    }
    assert!(fresh.messages.iter().all(|msg| {
        !msg.content.starts_with(replay::HEADER) && !msg.content.starts_with(REPLACEMENT)
    }));
}

fn assert_resumed_context(log: &[SessionEvent], provider: &MockPromptProvider) {
    assert_eq!(
        kinds(&log[2..]),
        [
            "user_message",
            "activity",
            "context_message",
            "assistant_message"
        ]
    );
    assert_eq!(log[3].payload, json!({"text": ACTIVITY_SENTINEL}));
    assert_eq!(log[4].payload, json!({"role": "user", "content": DIFF}));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_model_diff(&requests[0]);
    assert!(
        !serde_json::to_string(&requests[0])
            .unwrap()
            .contains(ACTIVITY_SENTINEL)
    );
}

const INLINE_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";

async fn put_attachment(
    kernel: &Kernel,
    name: &str,
    mime_type: &str,
    bytes_base64: &str,
) -> AttachmentRef {
    call(
        kernel,
        services::FILE_STORE,
        "put",
        json!({
            "scope_id": SESSION, "name": name, "mime_type": mime_type, "bytes_base64": bytes_base64,
        }),
    )
    .await
}

fn assert_attachment_message(
    request: &CompleteReq,
    prompt: &str,
    files: &[AttachmentRef; 2],
    local: &ResolveLocalRes,
) {
    assert!(
        !serde_json::to_string(request)
            .unwrap()
            .contains(&local.host_path)
    );
    let message = request
        .messages
        .iter()
        .find(|msg| msg.role == "user" && msg.content.starts_with(prompt))
        .unwrap();
    let [note, png] = files;
    for field in [
        &note.name,
        &note.id,
        &note.mime_type,
        &format!("{} B", note.size_bytes),
    ] {
        assert!(message.content.contains(field));
    }
    let [inline] = message.images.as_slice() else {
        panic!("expected one inline image")
    };
    assert_eq!(inline.id, png.id);
    assert_eq!(inline.name, png.name);
    assert_eq!(inline.mime_type, png.mime_type);
    assert_eq!(inline.size_bytes, png.size_bytes);
    assert_eq!(inline.data_base64, INLINE_PNG);
}

async fn run_turn_and_steer_attachments(kernel: &Kernel, files: &[AttachmentRef; 2]) {
    let first: TurnRes = call(
        kernel,
        services::LOOP,
        "run_turn",
        json!({
            "session_id": SESSION, "prompt": "first attachments", "attachments": files,
            "model_config": {"provider": PROVIDER, "model": "mock"},
        }),
    )
    .await;
    assert!(matches!(first.phase, LoopPhase::Completed { .. }));
    let pending = run_turn(kernel, "wait for attachments", Some(0)).await;
    assert_eq!(pending.phase, LoopPhase::PendingModel);
    let steered: SteerRes = call(
        kernel,
        services::LOOP,
        "steer",
        json!({
            "session_id": SESSION, "content": "steered attachments", "attachments": files,
        }),
    )
    .await;
    assert_eq!(steered.queued, 1);
    let resumed = resume(kernel).await;
    assert!(matches!(resumed.phase, LoopPhase::Completed { .. }));
}

#[tokio::test]
async fn initial_and_steered_attachments_reach_model_without_host_paths() {
    let host = crate::DynachoHost::boot_in_memory(&crate::PluginsConfig::default(), false)
        .await
        .unwrap();
    let kernel = &host.kernel;
    let provider = Arc::new(MockPromptProvider::default());
    kernel
        .register_plugin(provider.clone(), Payload::empty())
        .await
        .unwrap();
    create_session(kernel).await;
    let files = [
        put_attachment(kernel, "note.txt", "text/plain", "aGVsbG8=").await,
        put_attachment(kernel, "pixel.png", "image/png", INLINE_PNG).await,
    ];
    let local: ResolveLocalRes = call(
        kernel,
        services::FILE_STORE,
        "resolve_local",
        json!({"id": files[0].id}),
    )
    .await;
    run_turn_and_steer_attachments(kernel, &files).await;
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_attachment_message(&requests[0], "first attachments", &files, &local);
        assert_attachment_message(&requests[1], "steered attachments", &files, &local);
    }
    let compute: SessionComputeRes = call(
        kernel,
        services::COMPUTE,
        "get_session_compute",
        json!({"session_id": SESSION}),
    )
    .await;
    assert!(compute.pin.is_none());
    host.shutdown().await;
}
