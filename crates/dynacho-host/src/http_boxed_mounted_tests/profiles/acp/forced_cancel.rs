use std::sync::atomic::AtomicBool;

use dyna_accounts_contracts::PromptOutcome;
use nacho_kernel::InterceptOutcome;

use super::*;

#[derive(Default)]
struct HoldDeclaration {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl PluginInstance for HoldDeclaration {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.hold-cli-declaration".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.intercept("dyna.tools.declarations", 50)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        _: &'a str,
        payload: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(InterceptOutcome::Pass(payload))
        })
    }
}

#[tokio::test]
async fn narrow_acp_follow_up_preserves_the_busy_bearer_after_forced_cancel() -> TestResult {
    let script = include_str!("../../../tests/agent_cli_mount/recovery/forced_cancel/peer.sh");
    let (mounted, mut rx) = mount_case(Case::Normal, true, true, Some(script)).await?;
    let hold = Arc::new(HoldDeclaration::default());
    let kernel = &mounted.host.kernel;
    kernel
        .register_plugin(hold.clone(), Payload::empty())
        .await?;
    add_account(&mounted, ACCOUNT).await?;
    configure_cli(&mounted, Some(true)).await?;
    let sid = &mounted.session_id;
    post(
        &mounted,
        sid,
        "Hold this narrow prompt, marker Force-Cancel-94.",
    )
    .await?;
    let accepted = wait_for_accepted(&mounted, sid).await?;
    let initial = wire(&mounted, "session/new")?;
    assert_eq!(initial.len(), 1);
    let descriptor = initial[0]["params"]["mcpServers"][0].clone();
    assert!(
        descriptor["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/mcp/{sid}/sandbox"))
    );
    let old = descriptor.clone();
    hold.armed.store(true, Ordering::SeqCst);
    let listing = tokio::spawn(async move { rpc(&old, "tools/list", Value::Null).await.unwrap() });
    timeout(LIMIT, hold.entered.notified()).await?;

    let detached = force_stop(&mounted, &mut rx, sid).await?;
    assert_eq!(detached.owner, accepted.owner);
    assert!(!listing.is_finished());
    assert_refused_follow_up(&mounted, &mut rx, sid, &descriptor).await?;
    assert!(!listing.is_finished());

    hold.release.notify_one();
    let (status, listed) = timeout(LIMIT, listing).await??;
    assert_eq!(status, 200);
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "code_exec");
    mounted.host.shutdown().await;
    Ok(())
}

async fn wait_for_accepted(mounted: &Mounted, sid: &str) -> TestResult<SessionBindingRes> {
    timeout(LIMIT, async {
        loop {
            let facts = binding(mounted, sid).await?;
            if facts.in_flight
                && facts
                    .last_prompt
                    .as_ref()
                    .is_some_and(|p| p.outcome == PromptOutcome::Accepted)
            {
                break Ok::<_, Box<dyn std::error::Error>>(facts);
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

async fn force_stop(
    mounted: &Mounted,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    sid: &str,
) -> TestResult<SessionBindingRes> {
    let started = tokio::time::Instant::now();
    let _: Value = timeout(
        LIMIT,
        call(
            &mounted.host.kernel,
            services::LOOP,
            "cancel_turn",
            json!({"session_id":sid}),
        ),
    )
    .await??;
    assert!(started.elapsed() >= Duration::from_secs(14));
    assert_eq!(settle(rx, sid).await?["outcome"], "stopped");
    let detached = binding(mounted, sid).await?;
    assert!(!detached.in_flight);
    Ok(detached)
}

async fn assert_refused_follow_up(
    mounted: &Mounted,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    sid: &str,
    descriptor: &Value,
) -> TestResult {
    post(
        mounted,
        sid,
        "Keep this narrow follow-up behind the busy fence.",
    )
    .await?;
    let refused = settle(rx, sid).await?;
    assert_eq!(refused["outcome"], "failed", "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("CLI work is still in flight"),
        "{refused}"
    );
    assert_eq!(wire(mounted, "session/new")?.len(), 1);
    assert!(wire(mounted, "session/resume")?.is_empty());
    assert_eq!(wire(mounted, "session/prompt")?.len(), 1);
    assert_eq!(rpc(descriptor, "ping", Value::Null).await?.0, 200);

    Ok(())
}
