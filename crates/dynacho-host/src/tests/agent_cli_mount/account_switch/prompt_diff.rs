use std::sync::atomic::{AtomicBool, Ordering};

use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use nacho_kernel::{BoxFuture, Context, InterceptOutcome, KernelError, Manifest, PluginInstance};

use super::*;
use crate::tests::durable_context_events::replay::apply_update;

const HEADER: &str = "[System context updated]";
const REPLACEMENT: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";
const ONE: &str = "PromptMarkerOne-31";
const TWO: &str = "PromptMarkerTwo-47";

#[derive(Default)]
struct MarkerSection(AtomicBool);

impl PluginInstance for MarkerSection {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.account-switch-marker-section".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.intercept(topics::AGENT_SYSTEM_PROMPT, 50)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        _: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let mut prompt: SystemPromptPayload = input.parse_json()?;
            prompt.sections.push(SystemPromptSection {
                id: "test.marker".to_owned(),
                priority: 50,
                content: if self.0.load(Ordering::Relaxed) {
                    TWO
                } else {
                    ONE
                }
                .to_owned(),
            });
            Ok(InterceptOutcome::Pass(Payload::json(&prompt)?))
        })
    }
}

fn launch_prompt<'a>(frames: &'a [Value], account: &str) -> &'a str {
    let launch = frames
        .iter()
        .find(|f| f["account"] == account && f["method"] == "session/new")
        .unwrap_or_else(|| panic!("no session/new for {account}"));
    launch["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
        .as_str()
        .expect("Antigravity launch system prompt")
}

#[tokio::test]
async fn account_switch_delivers_only_real_prompt_updates() {
    for changed in [false, true] {
        let mut room = SwitchRoom::boot(AGY, true).await;
        let marker = Arc::new(MarkerSection::default());
        room.host
            .kernel
            .register_plugin(marker.clone(), Payload::empty())
            .await
            .unwrap();
        room.dm(HISTORY).await;
        assert_completed(&room.settled().await, A_ANSWER);
        marker.0.store(changed, Ordering::Relaxed);
        room.dm(REFUSED).await;
        assert_quota_continuation(&mut room).await;
        let frames = room.wire();
        room.finish().await;

        let [history, refused, fresh] = prompts(&frames)[..] else {
            panic!("expected two prompts on A and one on B");
        };
        assert_fresh_b(&frames);
        let a_prompt = launch_prompt(&frames, A);
        let b_prompt = launch_prompt(&frames, B);
        assert_eq!(a_prompt.lines().filter(|line| *line == ONE).count(), 1);
        assert!(!a_prompt.contains(TWO));
        assert_eq!(history["account"], A);
        assert_eq!(refused["account"], A);
        assert_eq!(fresh["account"], B);
        for frame in [history, refused, fresh] {
            assert!(!prompt_text(frame).contains(REPLACEMENT));
        }
        assert!(!prompt_text(history).contains(HEADER));
        assert!(!prompt_text(fresh).contains(HEADER));
        let refused = prompt_text(refused);
        assert_eq!(refused.matches(HEADER).count(), usize::from(changed));
        assert_eq!(b_prompt.contains(TWO), changed);
        assert_eq!(b_prompt.contains(ONE), !changed);
        if changed {
            assert_eq!(b_prompt, a_prompt.replacen(ONE, TWO, 1));
            let patch = refused
                .split("\n\n")
                .find_map(|block| block.strip_prefix(HEADER)?.strip_prefix('\n'))
                .expect("single prompt patch at a block boundary");
            assert_eq!(apply_update(a_prompt.to_owned(), patch), b_prompt);
        } else {
            assert_eq!(a_prompt, b_prompt);
        }
    }
}
