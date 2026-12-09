use nacho_contracts::{agent::CompactRes, llm::CompleteReq, services};
use serde_json::json;

use super::super::{SESSION, call};
use super::{
    Arc, HEADER, LoopPhase, MockPromptProvider, OLD, Ordering, apply_update, boot, close,
    create_session, run_turn,
};

const REPLACEMENT_HEADER: &str = "[Your current instructions. They replace the system prompt at the start of this conversation.]";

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

    provider.changed.store(false, Ordering::Relaxed);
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
    provider.changed.store(true, Ordering::Relaxed);
    let updated = run_turn(&kernel, "first change after compaction", None).await;
    assert!(matches!(updated.phase, LoopPhase::Completed { .. }));
    close(kernel).await;

    let expected = capture_fresh_prompt().await;
    let requests = provider.requests.lock().unwrap();
    let [_, _, changed, summary, next, updated] = requests.as_slice() else {
        panic!("expected five turn requests and one compaction summary");
    };
    assert!(
        changed
            .messages
            .iter()
            .any(|msg| msg.content.starts_with(HEADER))
    );
    assert!(summary.messages[1].content.contains(&oversized));
    assert_eq!(next.messages[0].role, "system");
    assert_eq!(next.messages[0].content, format!("{OLD}\n\nFirst\n\nThird"));
    assert_retained_history(next);
    assert_no_updates(next);
    assert_eq!(updated.messages[0].content, next.messages[0].content);
    assert_replays_one_update(updated, &expected);
}

async fn capture_fresh_prompt() -> String {
    let fresh_provider = Arc::new(MockPromptProvider {
        controlled_sections: true,
        ..Default::default()
    });
    fresh_provider.changed.store(true, Ordering::Relaxed);
    let fresh_kernel = boot(None, &fresh_provider).await;
    create_session(&fresh_kernel).await;
    let fresh = run_turn(&fresh_kernel, "capture the current prompt", None).await;
    assert!(matches!(fresh.phase, LoopPhase::Completed { .. }));
    close(fresh_kernel).await;
    let fresh_requests = fresh_provider.requests.lock().unwrap();
    let [request] = fresh_requests.as_slice() else {
        panic!("expected one fresh request");
    };
    assert_eq!(request.messages[0].role, "system");
    assert_no_updates(request);
    request.messages[0].content.clone()
}

fn assert_retained_history(next: &CompleteReq) {
    assert!(
        next.messages.iter().any(|message| {
            message.role == "user"
                && message.content
                    == "[Conversation compacted: summary of earlier turns]\n\nmock answer"
        }),
        "missing retained compaction summary"
    );
    assert!(
        next.messages
            .iter()
            .any(|message| { message.role == "user" && message.content == "recent change" }),
        "missing retained recent turn"
    );
}

fn assert_no_updates(request: &CompleteReq) {
    assert!(
        request.messages.iter().all(|message| {
            !message.content.starts_with(HEADER) && !message.content.starts_with(REPLACEMENT_HEADER)
        }),
        "unexpected prompt update"
    );
}

fn assert_replays_one_update(updated: &CompleteReq, expected: &str) {
    assert_eq!(updated.messages[0].role, "system");
    let mut updates = updated.messages.iter().filter_map(|message| {
        assert!(!message.content.starts_with(REPLACEMENT_HEADER));
        let patch = message.content.strip_prefix(HEADER)?;
        assert_eq!(message.role, "user");
        Some(patch)
    });
    let patch = updates.next().expect("missing change after compaction");
    assert!(
        updates.next().is_none(),
        "more than one update after compaction"
    );
    assert_eq!(
        apply_update(updated.messages[0].content.clone(), patch),
        expected
    );
}
