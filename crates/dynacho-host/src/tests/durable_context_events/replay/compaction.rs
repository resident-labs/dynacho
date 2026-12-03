use nacho_contracts::{agent::CompactRes, services};
use serde_json::json;

use super::super::{SESSION, call};
use super::{
    Arc, HEADER, LoopPhase, MockPromptProvider, NEW, Ordering, boot, close, create_session,
    run_turn,
};

#[tokio::test]
async fn compacted_history_keeps_the_rebuilt_prompt_without_its_old_updates() {
    let provider = Arc::new(MockPromptProvider {
        controlled_sections: true,
        ..Default::default()
    });
    let kernel = boot(None, &provider).await;
    create_session(&kernel).await;
    let oversized = "oversized earlier turn ".repeat(3_200);
    for prompt in ["early turn", &oversized] {
        let turn = run_turn(&kernel, prompt, None).await;
        assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    }
    provider.changed.store(true, Ordering::Relaxed);
    let changed = run_turn(&kernel, "recent change", None).await;
    assert!(matches!(changed.phase, LoopPhase::Completed { .. }));

    let compact: CompactRes = call(
        &kernel,
        services::LOOP,
        "compact",
        json!({"session_id": SESSION}),
    )
    .await;
    assert!(compact.compacted);
    let next = run_turn(&kernel, "after compaction", None).await;
    assert!(matches!(next.phase, LoopPhase::Completed { .. }));
    close(kernel).await;

    let requests = provider.requests.lock().unwrap();
    let [_, _, changed, summary, next] = requests.as_slice() else {
        panic!("expected four turn requests and one compaction summary");
    };
    assert!(
        changed
            .messages
            .iter()
            .any(|msg| msg.content.starts_with(HEADER))
    );
    assert!(summary.messages[1].content.contains(&oversized));
    assert_eq!(next.messages[0].role, "system");
    assert_eq!(
        next.messages[0].content,
        format!("{NEW}\n\nFirst\n\nSecond\n\nThird")
    );
    assert!(
        next.messages
            .iter()
            .all(|msg| !msg.content.starts_with(HEADER)),
        "the compacted conversation retained a patch for the old system prompt"
    );
}
