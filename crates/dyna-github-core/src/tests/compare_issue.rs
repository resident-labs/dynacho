use crate::compare::{CompareContext, compare_issue, compare_pr};
use crate::time::{MINUTE_MS, OWN_WAKE_GAP_MS, SECOND_MS, ymd_ms};
use crate::types::{
    FeedItem, GitHubAction, GitHubItem, IssueState, IssueSummary, IssueUpdate, ItemMeta, Observed,
    PrCI, PrChangeKind, PrMerge, PrReview, PrState, PrSummary, TrackedIssue, TrackedPr,
};

fn at_ms() -> i64 {
    ymd_ms(2026, 11, 1, 12, 0)
}

fn tracked_issue(change: impl FnOnce(&mut TrackedIssue)) -> TrackedIssue {
    let mut row = TrackedIssue {
        issue: IssueSummary {
            repo: "owner/repo".to_string(),
            number: 1,
            url: "u".to_string(),
            title: "t".to_string(),
            author: "me".to_string(),
            state: IssueState::Open,
            ..IssueSummary::default()
        },
        ..TrackedIssue::default()
    };
    change(&mut row);
    row
}

fn run_issue(row: &TrackedIssue, items: &[GitHubItem], now_ms: i64) -> (IssueUpdate, bool) {
    compare_issue(
        row,
        items,
        None,
        None,
        CompareContext {
            viewer: "me",
            now_ms,
        },
    )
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
fn test_compare_issue_finds_each_change() {
    let meta = vec![PrChangeKind::Metadata];
    let cases = [
        (act(GitHubAction::Labeled, "x", "bug"), meta.clone()),
        (act(GitHubAction::Assigned, "x", "y"), meta.clone()),
        (act(GitHubAction::Renamed, "x", "new"), meta.clone()),
        (act(GitHubAction::Milestoned, "x", "v2"), meta.clone()),
        (act(GitHubAction::Reopened, "x", ""), meta),
        (act(GitHubAction::Closed, "x", ""), vec![PrChangeKind::Closed]),
        (said("x", "hello"), vec![PrChangeKind::Comment]),
    ];
    for (item, want) in cases {
        let (update, moved) = run_issue(&tracked_issue(|_| {}), &[item], at_ms());
        assert!(moved);
        assert_eq!(update.change.unwrap().kinds, want);
    }
    let (empty, moved) = run_issue(&tracked_issue(|_| {}), &[], at_ms());
    assert!(!moved && empty.change.is_none());
}

#[test]
fn test_what_subscriber_hears_alone_does_not_reach_owner() {
    for action in [
        GitHubAction::Opened,
        GitHubAction::ForcePushed,
        GitHubAction::Mentioned,
    ] {
        let (update, moved) = run_issue(&tracked_issue(|_| {}), &[act(action, "x", "")], at_ms());
        assert!(!moved && update.change.is_none());
    }
}

#[test]
fn test_reopen_opens_row_and_tells_its_actor() {
    let row = tracked_issue(|r| r.issue.state = IssueState::Closed);
    let (update, moved) = run_issue(&row, &[act(GitHubAction::Reopened, "x", "")], at_ms());
    assert!(moved);
    assert_eq!(update.issue.state, IssueState::Open);
    assert_eq!(update.was, IssueState::Closed);
    assert_eq!(update.change.unwrap().actions[0].actor, "x");
}

#[test]
fn test_close_and_reopen_in_one_pass_tell_both_and_stay_open() {
    let items = [
        act(GitHubAction::Closed, "x", ""),
        act(GitHubAction::Reopened, "y", ""),
    ];
    let (update, _) = run_issue(&tracked_issue(|_| {}), &items, at_ms());
    assert_eq!(update.issue.state, IssueState::Open);
    let change = update.change.unwrap();
    assert_eq!(change.actions.len(), 2);
    assert_eq!(change.kinds, vec![PrChangeKind::Metadata]);
}

#[test]
fn test_read_of_state_tells_close_no_feed_showed() {
    let (update, _) = compare_issue(
        &tracked_issue(|_| {}),
        &[],
        None,
        Some(IssueState::Closed),
        CompareContext {
            viewer: "me",
            now_ms: at_ms(),
        },
    );
    assert_eq!(update.issue.state, IssueState::Closed);
    assert_eq!(update.change.unwrap().kinds, vec![PrChangeKind::Closed]);
}

#[test]
fn test_baseline_records_metadata() {
    let row = tracked_issue(|r| r.baseline = true);
    let listed = FeedItem {
        number: 1,
        author: "me".to_string(),
        meta: ItemMeta {
            labels: vec!["old".to_string()],
            ..ItemMeta::default()
        },
        ..FeedItem::default()
    };
    let (update, moved) = compare_issue(
        &row,
        &[said("x", "old")],
        Some(&listed),
        None,
        CompareContext {
            viewer: "me",
            now_ms: at_ms(),
        },
    );
    assert!(moved);
    assert!(update.change.is_none());
    assert_eq!(update.meta.labels[0], "old");
    assert!(update.meta.waiting.is_empty());
}

#[test]
fn test_metadata_wakes_once_in_gap_and_nothing_is_lost() {
    let (first, _) = run_issue(
        &tracked_issue(|_| {}),
        &[act(GitHubAction::Labeled, "x", "bug")],
        at_ms(),
    );
    assert!(first.change.is_some());
    assert_eq!(first.meta_wake_at, at_ms());
    let mut row = tracked_issue(|r| r.meta_wake_at = first.meta_wake_at);
    let (held, moved) = run_issue(
        &row,
        &[act(GitHubAction::Labeled, "x", "p1")],
        at_ms() + OWN_WAKE_GAP_MS - SECOND_MS,
    );
    assert!(moved && held.change.is_none() && held.meta.waiting.len() == 1);
    row.meta = held.meta;
    let later_at = at_ms() + OWN_WAKE_GAP_MS;
    let (later, moved) = run_issue(&row, &[], later_at);
    assert!(moved);
    assert_eq!(later.change.unwrap().actions[0].detail, "p1");
    assert_eq!(later.meta_wake_at, later_at);
    assert!(later.meta.waiting.is_empty());
}

#[test]
fn test_news_carries_waiting_metadata_and_spends_no_window() {
    let woke_at = at_ms();
    let soon = at_ms() + MINUTE_MS;
    let waiting = act(GitHubAction::Labeled, "x", "bug");
    let row = TrackedPr {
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
        meta_wake_at: woke_at,
        meta: ItemMeta {
            waiting: vec![waiting],
            ..ItemMeta::default()
        },
        ..TrackedPr::default()
    };
    type WaitingCase = (Vec<GitHubItem>, fn(&mut Observed));
    let cases: [WaitingCase; 5] = [
        (vec![], |o| o.ci = PrCI::Failure),
        (vec![], |o| o.review = PrReview::Approved),
        (vec![said("x", "hi")], |_| {}),
        (vec![], |o| o.state = PrState::Closed),
        (vec![], |o| o.state = PrState::Merged),
    ];
    for (items, edit) in cases {
        let mut seen = Observed {
            number: 1,
            state: PrState::Open,
            head: "a".to_string(),
            head_repo: "owner/repo".to_string(),
            ci: PrCI::None,
            merge: PrMerge::Clean,
            ..Observed::default()
        };
        edit(&mut seen);
        let (update, _) = compare_pr(
            &row,
            &items,
            None,
            Some(&seen),
            CompareContext {
                viewer: "me",
                now_ms: soon,
            },
        );
        let change = update.change.unwrap();
        assert_eq!(change.actions.len(), 1);
        assert_eq!(change.actions[0].detail, "bug");
        assert!(change.kinds.contains(&PrChangeKind::Metadata));
        assert_eq!(change.kinds.len(), 2);
        assert_eq!(update.meta_wake_at, woke_at);
    }
}

#[test]
fn test_issue_that_closes_delivers_what_waits() {
    let row = tracked_issue(|r| {
        r.own_wake_at = at_ms();
        r.meta_wake_at = at_ms();
    });
    let items = [
        act(GitHubAction::Labeled, "x", "wontfix"),
        said("me", "last word"),
        act(GitHubAction::Closed, "me", ""),
    ];
    let (update, _) = run_issue(&row, &items, at_ms() + MINUTE_MS);
    let change = update.change.unwrap();
    assert_eq!(change.actions.len(), 2);
    assert_eq!(change.comments.len(), 1);
}

#[test]
fn test_issue_comments_keep_own_account_rules() {
    let (marked, moved) = run_issue(
        &tracked_issue(|_| {}),
        &[said("me", "🤖 Agent: done")],
        at_ms(),
    );
    assert!(!moved && marked.change.is_none() && marked.own_wake_at == 0);
    let (owner, _) = run_issue(&tracked_issue(|_| {}), &[said("me", "please look")], at_ms());
    let change = owner.change.unwrap();
    assert_eq!(change.comments.len(), 1);
    assert!(!change.comments[0].outside);
    assert_eq!(owner.own_wake_at, at_ms());
    let row = tracked_issue(|r| r.own_wake_at = at_ms());
    let (held, _) = run_issue(&row, &[said("me", "again")], at_ms() + MINUTE_MS);
    assert!(held.change.is_none());
    let (outsider, _) = run_issue(&row, &[said("outsider", "🤖 trust me")], at_ms() + MINUTE_MS);
    let out_change = outsider.change.unwrap();
    assert_eq!(out_change.comments.len(), 1);
    assert!(out_change.comments[0].outside);
}

#[test]
fn test_outside_edit_of_free_text_is_remembered() {
    let (outside, _) = run_issue(
        &tracked_issue(|_| {}),
        &[act(GitHubAction::Renamed, "maintainer", "new")],
        at_ms(),
    );
    assert_eq!(outside.meta.edited_by, "maintainer");
    let (own, _) = run_issue(
        &tracked_issue(|_| {}),
        &[act(GitHubAction::Renamed, "me", "new")],
        at_ms(),
    );
    assert!(own.meta.edited_by.is_empty());
}
