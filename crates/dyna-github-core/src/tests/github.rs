use std::sync::Arc;

use crate::client::GitHubClient;
use crate::tests::fake_github::{FakeComment, FakeGitHub, FakeIssue, FakeMeta, FakePull};
use crate::time::{MINUTE_MS, SECOND_MS, ymd_ms};
use crate::types::PrReview;

#[tokio::test]
async fn test_pull_sends_etag_and_reuses_answer() {
    let server = FakeGitHub::new();
    let c = server.client();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 4,
        title: "first".to_string(),
        ..FakePull::default()
    });
    let first = c.pull("owner/repo", 4).await.unwrap();
    assert_eq!(first.title, "first");
    assert_eq!(first.head, "head1");
    assert!(server.sent_etags().is_empty());
    let second = c.pull("owner/repo", 4).await.unwrap();
    assert_eq!(second, first);
    let (_, rest, not_modified) = server.counts();
    assert_eq!((rest, not_modified), (2, 1));
    server.edit("owner/repo", 4, |p| p.title = "second".to_string());
    let third = c.pull("owner/repo", 4).await.unwrap();
    assert_eq!(third.title, "second");
    assert_eq!(server.sent_etags().len(), 2);
}

#[tokio::test]
async fn test_pull_missing() {
    let server = FakeGitHub::new();
    let c = server.client();
    assert!(c.pull("owner/repo", 4).await.unwrap_err().is_not_found());
    assert!(c.pull("owner/../repo", 4).await.unwrap_err().is_not_found());
}

#[tokio::test]
async fn test_read_asks_once_for_every_pr() {
    let server = FakeGitHub::new();
    let c = server.client();
    let numbers: Vec<i64> = (1..=20).collect();
    for &number in &numbers {
        server.add(FakePull {
            repo: "owner/repo".to_string(),
            number,
            ..FakePull::default()
        });
    }
    let pulls = c.read("owner/repo", &numbers).await.unwrap();
    assert_eq!(pulls.len(), 20);
    assert_eq!(c.viewer(), "owner-account");
    let (graphql, rest, _) = server.counts();
    assert_eq!((graphql, rest), (1, 0));
    assert_eq!(server.query_sizes(), vec![20]);
}

#[tokio::test]
async fn test_read_with_nothing_to_ask_makes_no_query() {
    let server = FakeGitHub::new();
    let c = server.client();
    let pulls = c.read("owner/repo", &[]).await.unwrap();
    assert!(pulls.is_empty());
    assert_eq!(server.counts().0, 0);
}

#[tokio::test]
async fn test_read_keeps_others_when_one_pr_is_gone() {
    let server = FakeGitHub::new();
    let c = server.client();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakePull::default()
    });
    let pulls = c.read("owner/repo", &[1, 2]).await.unwrap();
    assert_eq!(pulls.len(), 1);
    assert!(pulls.contains_key(&1));
}

#[tokio::test]
async fn test_read_tells_reviews_where_no_branch_rule_decides() {
    let server = FakeGitHub::new();
    let c = server.client();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        latest_reviews: vec!["APPROVED".to_string(), "CHANGES_REQUESTED".to_string()],
        ..FakePull::default()
    });
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 2,
        latest_reviews: vec!["APPROVED".to_string()],
        ..FakePull::default()
    });
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 3,
        review_decision: "REVIEW_REQUIRED".to_string(),
        latest_reviews: vec!["APPROVED".to_string()],
        ..FakePull::default()
    });
    let pulls = c.read("owner/repo", &[1, 2, 3]).await.unwrap();
    assert_eq!(pulls[&1].review, PrReview::ChangesRequested);
    assert_eq!(pulls[&2].review, PrReview::Approved);
    assert_eq!(pulls[&3].review, PrReview::ReviewRequired);
}

#[tokio::test]
async fn test_viewer_loads_once_and_quiet_client_asks_no_more() {
    let server = FakeGitHub::new();
    let c = server.client();
    for _ in 0..3 {
        c.load_viewer().await.unwrap();
        assert_eq!(c.viewer(), "owner-account");
    }
    assert_eq!(server.counts().0, 1);
}

#[tokio::test]
async fn test_low_quota_holds_until_reset_or_more_room() {
    let server = FakeGitHub::new();
    let c = server.client();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakePull::default()
    });
    let reset = server.now_ms() + 30 * MINUTE_MS;
    server.set_quota(5000, 999, reset);
    c.read("owner/repo", &[1]).await.unwrap();
    assert_eq!(c.low(), (reset, true));
    server.set_quota(5000, 1000, reset);
    c.read("owner/repo", &[1]).await.unwrap();
    assert!(!c.low().1);
    server.set_quota(5000, 1, reset);
    c.read("owner/repo", &[1]).await.unwrap();
    server.advance_clock(31 * MINUTE_MS);
    assert!(!c.low().1);
}

#[tokio::test]
async fn test_refusal_pauses_until_githubs_wait_ends() {
    let server = FakeGitHub::new();
    let c = server.client();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakePull::default()
    });
    server.refuse_for(120);
    assert!(c.read("owner/repo", &[1]).await.unwrap_err().is_paused());
    server.refuse_for(0);
    assert!(c.read("owner/repo", &[1]).await.unwrap_err().is_paused());
    assert_eq!(server.counts().0, 0);
    server.advance_clock(121 * SECOND_MS);
    c.read("owner/repo", &[1]).await.unwrap();
}

#[tokio::test]
async fn test_bad_token_reports_no_token() {
    let server = FakeGitHub::new();
    let c = GitHubClient::new("not-the-token", Arc::clone(&server));
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakePull::default()
    });
    let err = c.read("owner/repo", &[1]).await.unwrap_err();
    assert_eq!(err.to_string(), "GitHub HTTP 401");
}

#[tokio::test]
async fn test_read_counts_review_body_verdict_from_viewer() {
    let server = FakeGitHub::new();
    let c = server.client();
    let head = "0123456789abcdef0123456789abcdef01234567";
    let body = format!(
        "> 🤖 Review by Aria's agent swarm, Dyna, not by Aria.\n**Verdict: Approved at {head}**\n"
    );
    let at = ymd_ms(2026, 11, 3, 10, 0);
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        head: head.to_string(),
        reviews: vec![FakeComment {
            id: 1,
            author: "owner-account".to_string(),
            body: body.clone(),
            state: "COMMENTED".to_string(),
            at_ms: at,
            ..FakeComment::default()
        }],
        ..FakePull::default()
    });
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 2,
        head: head.to_string(),
        reviews: vec![FakeComment {
            id: 2,
            author: "someone".to_string(),
            body,
            state: "COMMENTED".to_string(),
            at_ms: at,
            ..FakeComment::default()
        }],
        ..FakePull::default()
    });
    let pulls = c.read("owner/repo", &[1, 2]).await.unwrap();
    assert_eq!(pulls[&1].review, PrReview::Approved);
    assert_eq!(pulls[&2].review, PrReview::None);
}

#[tokio::test]
async fn test_tracking_read_carries_metadata_sorted() {
    let server = FakeGitHub::new();
    let c = server.client();
    let meta = FakeMeta {
        labels: vec!["z".to_string(), "a".to_string()],
        assignees: vec!["y".to_string(), "x".to_string()],
        milestone: "v2".to_string(),
        body: "text".to_string(),
        reopens: 0,
    };
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        draft: true,
        meta: meta.clone(),
        ..FakePull::default()
    });
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 2,
        title: "bug".to_string(),
        state: "CLOSED".to_string(),
        meta,
        ..FakeIssue::default()
    });
    let pull = c.pull("owner/repo", 1).await.unwrap();
    assert_eq!(pull.meta.labels, vec!["a", "z"]);
    assert_eq!(pull.meta.assignees, vec!["x", "y"]);
    assert!(pull.draft);
    assert_eq!(pull.meta.milestone, "v2");
    assert!(!pull.meta.body.is_empty());
    let (repo, issue) = c.issue("owner/repo", 2).await.unwrap();
    assert_eq!(repo, "owner/repo");
    assert_eq!(issue.state, "closed");
    assert_eq!(issue.title, "bug");
    assert_eq!(issue.meta.labels[1], "z");
    assert_eq!(issue.meta.body, pull.meta.body);
}

#[tokio::test]
async fn test_issue_read_finds_nothing_at_pr_number_or_missing_repo() {
    let server = FakeGitHub::new();
    let c = server.client();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 4,
        ..FakePull::default()
    });
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 5,
        ..FakeIssue::default()
    });
    let (repo, issue) = c.issue("owner/repo", 5).await.unwrap();
    assert_eq!(repo, "owner/repo");
    assert!(!issue.url.is_empty());
    assert!(c.issue("owner/repo", 4).await.unwrap_err().is_not_found());
    assert!(c.issue("owner/../repo", 5).await.unwrap_err().is_not_found());
    server.hide_repo("owner/repo");
    assert!(c.issue("owner/repo", 5).await.unwrap_err().is_not_found());
}
