use nacho_contracts::agent::{LoopPhase, SystemPromptPayload, SystemPromptSection};

use super::{Arc, MockPromptProvider, NEW, OLD, Ordering, boot, close, create_session, run_turn};

mod compaction;

pub(super) const HEADER: &str = "[System context updated]\n";

pub(super) fn set_sections(prompt: &mut SystemPromptPayload, changed: bool) {
    prompt
        .sections
        .retain(|section| section.content.trim().is_empty());
    prompt.sections.extend(
        [(30, "Third"), (10, "First"), (20, "Second")]
            .into_iter()
            .filter(|&(priority, _)| priority != 20 || changed)
            .map(|(priority, text)| SystemPromptSection {
                id: text.to_owned(),
                priority,
                content: text.to_owned(),
            }),
    );
}

#[tokio::test]
async fn delivered_updates_reconstruct_the_current_prompt_from_the_first_system_message() {
    let provider = Arc::new(MockPromptProvider {
        controlled_sections: true,
        ..Default::default()
    });
    let kernel = boot(None, &provider).await;
    create_session(&kernel).await;
    for changed in [false, true, true, false] {
        provider.changed.store(changed, Ordering::Relaxed);
        let turn = run_turn(&kernel, "reply once", None).await;
        assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    }
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let first = &requests[0].messages[0];
        for (request, (changed, count)) in
            requests
                .iter()
                .zip([(false, 0), (true, 1), (true, 1), (false, 2)])
        {
            assert_eq!(request.messages[0].role, "system");
            assert_eq!(&request.messages[0].content, &first.content);
            let updates: Vec<_> = request
                .messages
                .iter()
                .filter_map(|msg| {
                    let update = msg.content.strip_prefix(HEADER)?;
                    assert_eq!(msg.role, "user");
                    Some(update)
                })
                .collect();
            assert_eq!(updates.len(), count);
            let reconstructed = updates
                .into_iter()
                .fold(first.content.clone(), apply_update);
            let expected = if changed {
                format!("{NEW}\n\nFirst\n\nSecond\n\nThird")
            } else {
                format!("{OLD}\n\nFirst\n\nThird")
            };
            assert_eq!(reconstructed, expected);
        }
    }
    close(kernel).await;
}

pub(in crate::tests) fn apply_update(old: String, update: &str) -> String {
    let old: Vec<_> = old.lines().collect();
    let mut next = Vec::new();
    let mut cursor = 0;
    for hunk in update.split("\n@@ ") {
        let (header, body) = hunk.trim_start_matches("@@ ").split_once(" @@\n").unwrap();
        let (from, to) = header.split_once(" +").unwrap();
        let (start, removed) = parse_range(from.strip_prefix('-').unwrap());
        let (target, inserted) = parse_range(to);
        next.extend_from_slice(&old[cursor..start]);
        assert_eq!(next.len(), target);
        let (minuses, pluses): (Vec<_>, Vec<_>) =
            body.lines().partition(|line| line.starts_with('-'));
        assert_eq!(minuses.len(), removed);
        assert_eq!(pluses.len(), inserted);
        assert!(
            minuses
                .iter()
                .map(|line| &line[1..])
                .eq(old[start..start + removed].iter().copied())
        );
        next.extend(pluses.iter().map(|line| line.strip_prefix('+').unwrap()));
        cursor = start + removed;
    }
    next.extend_from_slice(&old[cursor..]);
    next.join("\n")
}

fn parse_range(range: &str) -> (usize, usize) {
    let (start, len) = range.split_once(',').unwrap();
    let len = len.parse::<usize>().unwrap();
    (start.parse::<usize>().unwrap() - usize::from(len != 0), len)
}
