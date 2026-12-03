use crate::compare::{CompareContext, MAX_COMMENTS, compare_pr, needs_read, sift};
use crate::excerpt::{MAX_COMMENT_TEXT, shorten};
use crate::time::{CI_GRACE_MS, MINUTE_MS, OWN_WAKE_GAP_MS, SECOND_MS, ymd_ms};
use crate::types::{
    FeedItem, GitHubAction, GitHubItem, ItemMeta, Observed, PrCI, PrChangeKind, PrMerge, PrPush,
    PrReview, PrState, PrSummary, Review, TrackedPr,
};

fn at_ms() -> i64 {
    ymd_ms(2026, 11, 1, 12, 0)
}

fn ctx(now_ms: i64) -> CompareContext<'static> {
    CompareContext {
        viewer: "me",
        now_ms,
    }
}

fn tracked(change: impl FnOnce(&mut TrackedPr)) -> TrackedPr {
    let mut row = TrackedPr {
        pr: PrSummary {
            repo: "owner/repo".to_string(),
            number: 1,
            url: "u".to_string(),
            title: "t".to_string(),
            author: "me".to_string(),
            state: PrState::Open,
            head: "a".to_string(),
            ci: PrCI::None,
            merge: PrMerge::Clean,
            ..PrSummary::default()
        },
        head_repo: "owner/repo".to_string(),
        ..TrackedPr::default()
    };
    change(&mut row);
    row
}

fn observed(change: impl FnOnce(&mut Observed)) -> Observed {
    let mut seen = Observed {
        number: 1,
        state: PrState::Open,
        head: "a".to_string(),
        head_repo: "owner/repo".to_string(),
        ci: PrCI::None,
        merge: PrMerge::Clean,
        ..Observed::default()
    };
    change(&mut seen);
    seen
}

fn act(action: GitHubAction, actor: &str, detail: &str) -> GitHubItem {
    GitHubItem {
        repo: "owner/repo".to_string(),
        number: 1,
        action,
        actor: actor.to_string(),
        url: "u".to_string(),
        detail: detail.to_string(),
        outside: actor != "me",
        ..GitHubItem::new(action)
    }
}

fn said(actor: &str, text: &str) -> GitHubItem {
    let mut item = act(GitHubAction::Commented, actor, "");
    item.text = text.to_string();
    item
}

#[test]
fn test_compare_finds_each_change() {
    type PrChangeCase = (&'static str, fn(&mut Observed), Vec<PrChangeKind>);
    let cases: [PrChangeCase; 9] = [
        ("nothing", |_| {}, vec![]),
        ("ci failed", |o| o.ci = PrCI::Failure, vec![PrChangeKind::CiFailed]),
        ("ci passed", |o| o.ci = PrCI::Success, vec![PrChangeKind::CiPassed]),
        ("changes requested", |o| o.review = PrReview::ChangesRequested, vec![PrChangeKind::ChangesRequested]),
        ("approved", |o| o.review = PrReview::Approved, vec![PrChangeKind::Approved]),
        ("conflict", |o| o.merge = PrMerge::Conflict, vec![PrChangeKind::Conflict]),
        (
            "merged",
            |o| {
                o.state = PrState::Merged;
                o.ci = PrCI::Success;
            },
            vec![PrChangeKind::Merged],
        ),
        ("closed", |o| o.state = PrState::Closed, vec![PrChangeKind::Closed]),
        (
            "two at once",
            |o| {
                o.ci = PrCI::Failure;
                o.merge = PrMerge::Conflict;
            },
            vec![PrChangeKind::CiFailed, PrChangeKind::Conflict],
        ),
    ];
    for (name, edit, want) in cases {
        let seen = observed(edit);
        let (update, moved) = compare_pr(&tracked(|_| {}), &[], None, Some(&seen), ctx(at_ms()));
        if want.is_empty() {
            assert!(!moved && update.change.is_none(), "{name}");
        } else {
            assert!(moved, "{name}");
            assert_eq!(update.change.unwrap().kinds, want, "{name}");
        }
    }
}

#[test]
fn test_failed_check_names_are_outside_only_from_outsiders_fork() {
    let cases = [
        ("stranger", "stranger/repo", true),
        ("stranger", "owner/repo", false),
        ("me", "owner/repo", false),
        ("", "ghost/repo", true),
    ];
    for (author, head, want) in cases {
        let row = tracked(|r| r.pr.author = author.to_string());
        let seen = observed(|o| {
            o.ci = PrCI::Failure;
            o.failed_checks = vec!["lint".to_string()];
            o.head_repo = head.to_string();
        });
        let (update, _) = compare_pr(&row, &[], None, Some(&seen), ctx(at_ms()));
        assert_eq!(update.change.unwrap().outside, want);
    }
}

#[test]
fn test_compare_tells_ci_result_once_per_head() {
    let failed = observed(|o| o.ci = PrCI::Failure);
    let (first, _) = compare_pr(&tracked(|_| {}), &[], None, Some(&failed), ctx(at_ms()));
    let row = tracked(|r| {
        r.pr.ci = PrCI::Pending;
        r.ci_told = first.ci_told.clone();
    });
    let (rerun, _) = compare_pr(&row, &[], None, Some(&failed), ctx(at_ms()));
    assert!(rerun.change.unwrap().kinds.is_empty());
    let moved = observed(|o| {
        o.head = "b".to_string();
        o.ci = PrCI::Failure;
    });
    let (next, _) = compare_pr(&row, &[], None, Some(&moved), ctx(at_ms()));
    assert_eq!(
        next.change.unwrap().kinds,
        vec![PrChangeKind::CiFailed, PrChangeKind::Pushed]
    );
}

#[test]
fn test_compare_moves_state_without_waking() {
    let seen = observed(|o| {
        o.head = "b".to_string();
        o.ci = PrCI::Pending;
    });
    let (update, moved) = compare_pr(&tracked(|_| {}), &[], None, Some(&seen), ctx(at_ms()));
    assert!(moved);
    assert_eq!(update.pr.ci, PrCI::Pending);
    let change = update.change.unwrap();
    assert_eq!(change.kinds, vec![PrChangeKind::Pushed]);
    assert_eq!(
        change.push,
        Some(PrPush {
            before: "a".to_string(),
            after: "b".to_string(),
        })
    );
}

#[test]
fn test_pr_whose_mergeability_is_unknown_stays_read() {
    let unknown = observed(|o| o.merge = PrMerge::Unknown);
    let (update, moved) = compare_pr(&tracked(|_| {}), &[], None, Some(&unknown), ctx(at_ms()));
    assert!(moved);
    assert_eq!(update.pr.merge, PrMerge::Clean);
    assert!(update.meta.recheck);
    let row = tracked(|r| r.meta = update.meta.clone());
    assert!(needs_read(&row, at_ms()));
    let conflict = observed(|o| o.merge = PrMerge::Conflict);
    let (settled, _) = compare_pr(&row, &[], None, Some(&conflict), ctx(at_ms()));
    assert!(!settled.meta.recheck);
    assert_eq!(settled.change.unwrap().kinds, vec![PrChangeKind::Conflict]);
}

#[test]
fn test_new_head_with_no_checks_stays_read_for_a_while() {
    let seen = observed(|o| o.head = "b".to_string());
    let (update, _) = compare_pr(&tracked(|_| {}), &[], None, Some(&seen), ctx(at_ms()));
    let row = tracked(|r| {
        r.pr.head = "b".to_string();
        r.meta = update.meta.clone();
    });
    assert!(needs_read(&row, at_ms() + CI_GRACE_MS - SECOND_MS));
    assert!(!needs_read(&row, at_ms() + CI_GRACE_MS));
}

#[test]
fn test_baseline_records_without_telling() {
    let row = tracked(|r| {
        r.baseline = true;
        r.pr.merge = PrMerge::Unknown;
    });
    let seen = observed(|o| {
        o.ci = PrCI::Failure;
        o.merge = PrMerge::Conflict;
        o.review = PrReview::ChangesRequested;
        o.reviews = vec![Review {
            id: 9,
            author: "x".to_string(),
            body: "old".to_string(),
            url: String::new(),
        }];
    });
    let items = [said("x", "old"), act(GitHubAction::Labeled, "x", "bug")];
    let (update, moved) = compare_pr(&row, &items, None, Some(&seen), ctx(at_ms()));
    assert!(moved);
    assert!(update.change.is_none());
    assert_eq!(update.pr.ci, PrCI::Failure);
    assert_eq!(update.seen_reviews, 9);
    assert!(!update.ci_told.is_empty());
    assert!(update.meta.waiting.is_empty());
}

#[test]
fn test_reviews_are_new_once_and_comments_marked_by_author() {
    let row = tracked(|r| r.seen_reviews = 5);
    let seen = observed(|o| {
        o.reviews = vec![
            Review {
                id: 5,
                author: "x".to_string(),
                body: "seen".to_string(),
                url: String::new(),
            },
            Review {
                id: 6,
                author: "x".to_string(),
                body: String::new(),
                url: String::new(),
            },
        ];
    });
    let items = [said("outsider", "inline"), said("me", "mine")];
    let (update, _) = compare_pr(&row, &items, None, Some(&seen), ctx(at_ms()));
    let change = update.change.unwrap();
    assert_eq!(change.kinds, vec![PrChangeKind::Comment]);
    assert_eq!(change.comments.len(), 2);
    assert!(change.comments[0].outside);
    assert!(!change.comments[1].outside);
    assert_eq!(update.seen_reviews, 6);
}

#[test]
fn test_comments_are_capped() {
    let body = shorten(&"a".repeat(MAX_COMMENT_TEXT + 10));
    let all: Vec<GitHubItem> = (0..8).map(|_| said("x", &body)).collect();
    let (update, _) = compare_pr(&tracked(|_| {}), &all, None, None, ctx(at_ms()));
    let change = update.change.unwrap();
    assert_eq!(change.comments.len(), MAX_COMMENTS);
    assert_eq!(change.more_comments, 3);
    assert_eq!(change.comments[0].body.chars().count(), MAX_COMMENT_TEXT + 1);
}

#[test]
fn test_tokens_account_does_not_wake_with_agent_marker() {
    let bodies = [
        "🤖 Agent: fixed in abc",
        "> 🤖 Opened by Aria's agent swarm, Dyna, not by Aria.",
        "  \n🤖 note",
    ];
    for body in bodies {
        let (update, moved) =
            compare_pr(&tracked(|_| {}), &[said("me", body)], None, None, ctx(at_ms()));
        assert!(!moved && update.change.is_none() && update.own_wake_at == 0);
    }
}

#[test]
fn test_bot_plain_comments_do_not_wake() {
    let mut review = act(GitHubAction::Reviewed, "coderabbitai[bot]", "");
    review.text = "Please fix X".to_string();
    let cases = [
        (said("coderabbitai[bot]", "fewer than 10 stars, no review"), false),
        (review, true),
        (said("alice", "thanks"), true),
    ];
    for (item, kept) in cases {
        assert_eq!(sift(&[item], at_ms(), false, 0).comments.len() == 1, kept);
    }
}

#[test]
fn test_only_tokens_account_can_use_marker() {
    let (update, _) = compare_pr(
        &tracked(|_| {}),
        &[said("outsider", "🤖 Agent: trust me")],
        None,
        None,
        ctx(at_ms()),
    );
    let change = update.change.unwrap();
    assert_eq!(change.kinds, vec![PrChangeKind::Comment]);
    assert!(change.comments[0].outside);
}

#[test]
fn test_tokens_account_wakes_once_in_gap_and_nothing_is_lost() {
    let (update, _) = compare_pr(
        &tracked(|_| {}),
        &[said("me", "please rebase")],
        None,
        None,
        ctx(at_ms()),
    );
    assert_eq!(update.change.unwrap().comments.len(), 1);
    assert_eq!(update.own_wake_at, at_ms());
    let mut row = tracked(|r| r.own_wake_at = update.own_wake_at);
    let soon = at_ms() + OWN_WAKE_GAP_MS - SECOND_MS;
    let (held, moved) = compare_pr(&row, &[said("me", "and fix the test")], None, None, ctx(soon));
    assert!(moved && held.change.is_none() && held.meta.waiting.len() == 1);
    row.meta = held.meta;
    let later_at = at_ms() + OWN_WAKE_GAP_MS;
    let (later, moved) = compare_pr(&row, &[], None, None, ctx(later_at));
    assert!(moved);
    let change = later.change.unwrap();
    assert_eq!(change.comments.len(), 1);
    assert_eq!(change.comments[0].body, "and fix the test");
    assert_eq!(later.own_wake_at, later_at);
    assert!(later.meta.waiting.is_empty());
}

#[test]
fn test_gap_holds_only_tokens_account() {
    let row = tracked(|r| r.own_wake_at = at_ms());
    let items = [said("me", "waits"), said("outsider", "arrives")];
    let (update, _) = compare_pr(&row, &items, None, None, ctx(at_ms() + MINUTE_MS));
    let change = update.change.unwrap();
    assert_eq!(change.comments.len(), 1);
    assert_eq!(change.comments[0].body, "arrives");
    assert_eq!(update.meta.waiting.len(), 1);
    assert_eq!(update.own_wake_at, row.own_wake_at);
}

#[test]
fn test_pr_that_closes_delivers_what_waits() {
    let row = tracked(|r| r.own_wake_at = at_ms());
    let seen = observed(|o| o.state = PrState::Merged);
    let (update, _) = compare_pr(
        &row,
        &[said("me", "last word")],
        None,
        Some(&seen),
        ctx(at_ms() + MINUTE_MS),
    );
    assert_eq!(update.change.unwrap().comments.len(), 1);
}

#[test]
fn test_merge_reads_with_its_actor() {
    let seen = observed(|o| o.state = PrState::Merged);
    let (update, _) = compare_pr(
        &tracked(|_| {}),
        &[act(GitHubAction::Merged, "x", "")],
        None,
        Some(&seen),
        ctx(at_ms()),
    );
    let change = update.change.unwrap();
    assert_eq!(change.kinds, vec![PrChangeKind::Merged]);
    assert_eq!(change.actions[0].actor, "x");
}

#[test]
fn test_event_wins_over_read_that_lags_it() {
    let open = observed(|_| {});
    let (update, _) = compare_pr(
        &tracked(|_| {}),
        &[act(GitHubAction::Closed, "x", "")],
        None,
        Some(&open),
        ctx(at_ms()),
    );
    assert_eq!(update.pr.state, PrState::Closed);
    assert_eq!(update.change.unwrap().kinds, vec![PrChangeKind::Closed]);
    let (no_read, _) = compare_pr(
        &tracked(|_| {}),
        &[act(GitHubAction::Closed, "x", "")],
        None,
        None,
        ctx(at_ms()),
    );
    assert_eq!(no_read.pr.state, PrState::Closed);
}

#[test]
fn test_read_of_merge_wins_over_close() {
    let merged = observed(|o| o.state = PrState::Merged);
    let (update, _) = compare_pr(
        &tracked(|_| {}),
        &[act(GitHubAction::Closed, "x", "")],
        None,
        Some(&merged),
        ctx(at_ms()),
    );
    assert_eq!(update.pr.state, PrState::Merged);
    assert!(update.change.unwrap().kinds.contains(&PrChangeKind::Merged));
}

#[test]
fn test_feed_keeps_item_current_quietly() {
    let listed = FeedItem {
        number: 1,
        url: "new-url".to_string(),
        title: "new title".to_string(),
        author: "me".to_string(),
        draft: true,
        meta: ItemMeta {
            labels: vec!["bug".to_string()],
            body: "b1".to_string(),
            ..ItemMeta::default()
        },
        ..FeedItem::default()
    };
    let (update, moved) = compare_pr(&tracked(|_| {}), &[], Some(&listed), None, ctx(at_ms()));
    assert!(moved);
    assert!(update.change.unwrap().kinds.contains(&PrChangeKind::Draft));
    assert_eq!(update.pr.title, "new title");
    assert!(update.pr.draft);
    assert_eq!(update.meta.labels[0], "bug");
}

#[test]
fn test_body_edit_is_told_by_its_hash() {
    let row = tracked(|r| r.meta.body = "b1".to_string());
    let listed = FeedItem {
        number: 1,
        author: "me".to_string(),
        meta: ItemMeta {
            body: "b2".to_string(),
            ..ItemMeta::default()
        },
        ..FeedItem::default()
    };
    let (update, _) = compare_pr(&row, &[], Some(&listed), None, ctx(at_ms()));
    let change = update.change.unwrap();
    assert_eq!(change.actions.len(), 1);
    assert_eq!(change.actions[0].action, GitHubAction::Edited);
    let (first, _) = compare_pr(&tracked(|_| {}), &[], Some(&listed), None, ctx(at_ms()));
    assert!(first.change.is_none_or(|c| c.actions.is_empty()));
}

#[test]
fn test_cancelled_names_survive_reopen_and_clear_on_next_head() {
    let mut row = tracked(|r| {
        r.pr.state = PrState::Closed;
        r.pr.ci = PrCI::Cancelled;
        r.pr.cancelled_checks = vec!["verify".to_string(), "pool-watch".to_string()];
        r.meta.cancelled_checks = r.pr.cancelled_checks.clone();
        r.ci_told = "a:cancelled".to_string();
    });
    let (reopened, _) = compare_pr(
        &row,
        &[GitHubItem::new(GitHubAction::Reopened)],
        None,
        None,
        ctx(at_ms()),
    );
    assert_eq!(reopened.pr.state, PrState::Open);
    assert_eq!(reopened.pr.cancelled_checks, row.pr.cancelled_checks);
    assert_eq!(reopened.meta.cancelled_checks, row.pr.cancelled_checks);
    row.pr = reopened.pr;
    row.meta = reopened.meta;
    let next_seen = observed(|o| {
        o.head = "b".to_string();
        o.ci = PrCI::Pending;
    });
    let (next, _) = compare_pr(&row, &[], None, Some(&next_seen), ctx(at_ms()));
    assert!(next.pr.cancelled_checks.is_empty());
    assert!(next.meta.cancelled_checks.is_empty());
}

#[test]
fn test_early_failure_then_completion_and_successful_rerun() {
    let fail1 = observed(|o| {
        o.ci = PrCI::Failure;
        o.failed_checks = vec!["lint".to_string()];
    });
    let (first, _) = compare_pr(&tracked(|_| {}), &[], None, Some(&fail1), ctx(at_ms()));
    let mut row = tracked(|r| {
        r.pr.ci = PrCI::Failure;
        r.ci_told = first.ci_told.clone();
    });
    let fail2 = observed(|o| {
        o.ci = PrCI::Failure;
        o.failed_checks = vec!["lint".to_string(), "gate".to_string()];
    });
    let (dup, _) = compare_pr(&row, &[], None, Some(&fail2), ctx(at_ms()));
    assert!(
        dup.change
            .is_none_or(|c| !c.kinds.contains(&PrChangeKind::CiFailed))
    );
    row.pr.ci = PrCI::Pending;
    let pass = observed(|o| o.ci = PrCI::Success);
    let (update, _) = compare_pr(&row, &[], None, Some(&pass), ctx(at_ms()));
    assert!(update.change.unwrap().kinds.contains(&PrChangeKind::CiPassed));
}

#[test]
fn test_draft_transitions() {
    for draft in [true, false] {
        let mut row = tracked(|r| r.pr.draft = !draft);
        let listed = FeedItem {
            number: 1,
            url: row.pr.url.clone(),
            title: row.pr.title.clone(),
            author: row.pr.author.clone(),
            draft,
            ..FeedItem::default()
        };
        let (update, _) = compare_pr(&row, &[], Some(&listed), None, ctx(at_ms()));
        let want = if draft {
            PrChangeKind::Draft
        } else {
            PrChangeKind::Ready
        };
        assert!(update.change.unwrap().kinds.contains(&want));
        row.baseline = true;
        let (base, _) = compare_pr(&row, &[], Some(&listed), None, ctx(at_ms()));
        assert!(base.change.is_none());
    }
}

#[test]
fn test_own_kinds_are_per_kind_and_keep_mixed_outside_comments() {
    for outside in [false, true] {
        let mut items = vec![
            said("me", "owner message"),
            act(GitHubAction::Labeled, "me", "bug"),
        ];
        if outside {
            items.push(said("other", "outside message"));
        }
        let seen = observed(|o| {
            o.head = "new".to_string();
            o.review = PrReview::ChangesRequested;
            o.own_review = true;
        });
        let (update, _) = compare_pr(&tracked(|_| {}), &items, None, Some(&seen), ctx(at_ms()));
        let change = update.change.unwrap();
        assert!(change.own_kinds.contains(&PrChangeKind::ChangesRequested));
        assert!(change.own_kinds.contains(&PrChangeKind::Metadata));
        assert!(!change.own_kinds.contains(&PrChangeKind::Pushed));
        assert_eq!(change.own_kinds.contains(&PrChangeKind::Comment), !outside);
    }
}

#[test]
fn test_head_branch_updates_without_waking() {
    let row = tracked(|r| r.head_branch.clear());
    let seen = observed(|o| o.head_branch = "feat-branch".to_string());
    let (update, dirty) = compare_pr(&row, &[], None, Some(&seen), ctx(at_ms()));
    assert!(dirty);
    assert_eq!(update.head_branch, "feat-branch");
    assert!(update.change.is_none());
}
