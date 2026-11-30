use std::collections::BTreeMap;
use std::sync::Arc;

use crate::client::GitHubClient;
use crate::feeds::{MAX_FEED_PAGES, Probe, parse_events};
use crate::tests::fake_github::{FakeComment, FakeGitHub, FakeIssue, FakePull};
use crate::time::{FEED_OVERLAP_MS, MINUTE_MS, SECOND_MS};
use crate::types::{GitHubAction, GitHubFeed, GitHubKind};

struct Feeder {
    client: GitHubClient<Arc<FakeGitHub>>,
    rows: BTreeMap<String, GitHubFeed>,
}

impl Feeder {
    fn new(server: &Arc<FakeGitHub>) -> Self {
        Self {
            client: server.client(),
            rows: BTreeMap::new(),
        }
    }

    async fn probe(&mut self) -> Probe {
        self.client.load_viewer().await.unwrap();
        let probe = self.client.probe("owner/repo", &self.rows).await.unwrap();
        for row in &probe.feeds {
            self.rows.insert(row.feed.clone(), row.clone());
        }
        probe
    }
}

async fn started() -> (Feeder, Arc<FakeGitHub>) {
    let server = FakeGitHub::new();
    let mut feeder = Feeder::new(&server);
    let first = feeder.probe().await;
    assert!(first.resync && first.items.is_empty());
    (feeder, server)
}

fn actions(probe: &Probe) -> Vec<String> {
    probe
        .items
        .iter()
        .map(|item| format!("{} {} {}", item.number, item.action.as_str(), item.actor))
        .collect()
}

#[tokio::test]
async fn test_started_feed_at_rest_costs_only_304s() {
    let server = FakeGitHub::new();
    let mut feeder = Feeder::new(&server);
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakePull::default()
    });
    feeder.probe().await;
    let (graphql, rest, cached) = server.counts();
    for _ in 0..5 {
        let probe = feeder.probe().await;
        assert!(probe.items.is_empty());
        assert!(probe.feeds.is_empty());
        assert!(probe.seen.is_empty());
        assert!(!probe.resync && !probe.moved);
    }
    let (now_gql, now_rest, now_cached) = server.counts();
    assert_eq!(now_gql, graphql);
    assert_eq!(now_rest - rest, 25);
    assert_eq!(now_cached - cached, 25);
}

#[tokio::test]
async fn test_each_action_has_one_record_with_its_real_actor() {
    let (mut f, server) = started().await;
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        author: "writer".to_string(),
        ..FakePull::default()
    });
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 2,
        author: "reporter".to_string(),
        ..FakeIssue::default()
    });
    assert_eq!(
        actions(&f.probe().await),
        vec!["1 opened writer", "2 opened reporter"]
    );
    server.edit_as("alice", "owner/repo", 1, |p| {
        p.meta.labels = vec!["bug".to_string()];
        p.meta.assignees = vec!["carol".to_string()];
        p.reviewers = vec!["dave".to_string()];
        p.title = "renamed".to_string();
        p.draft = true;
    });
    server.edit_issue_as("bob", "owner/repo", 2, |i| {
        i.state = "CLOSED".to_string();
        i.comments = vec![FakeComment {
            id: 7,
            author: "erin".to_string(),
            body: "hello".to_string(),
            ..FakeComment::default()
        }];
    });
    let probe = f.probe().await;
    assert_eq!(
        actions(&probe),
        vec![
            "1 labeled alice",
            "1 assigned alice",
            "1 renamed alice",
            "1 convert_to_draft alice",
            "1 review_requested alice",
            "2 closed bob",
            "2 commented erin",
        ]
    );
    assert_eq!(probe.seen.len(), 2);
    assert_eq!(probe.seen[&1].title, "renamed");
    assert!(probe.seen[&1].draft);
    assert_eq!(probe.items[1].detail, "carol");
    assert_eq!(probe.items[4].detail, "dave");
    assert!(probe.items[0].outside);
    assert_eq!(probe.items[0].kind, GitHubKind::Pr);
    assert_eq!(probe.items[6].kind, GitHubKind::Issue);
    assert_eq!(probe.items[6].text, "hello");
    assert_eq!(probe.items[6].author, "reporter");
    assert!(f.probe().await.items.is_empty());
}

#[tokio::test]
async fn test_merge_is_one_action_and_push_only_moves_item() {
    let (mut f, server) = started().await;
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakePull::default()
    });
    f.probe().await;
    server.edit("owner/repo", 1, |p| p.head = "new".to_string());
    let probe = f.probe().await;
    assert!(probe.items.is_empty() && probe.seen.contains_key(&1));
    server.edit("owner/repo", 1, |p| p.state = "MERGED".to_string());
    assert_eq!(actions(&f.probe().await), vec!["1 merged owner-account"]);
}

#[tokio::test]
async fn test_downtime_pages_back_and_misses_nothing() {
    let (mut f, server) = started().await;
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakeIssue::default()
    });
    f.probe().await;
    let count = 95usize;
    for n in 0..count {
        server.edit_issue_as("x", "owner/repo", 1, |i| {
            i.meta.labels.push(format!("l{n}"));
        });
        server.sleep(MINUTE_MS);
    }
    let probe = f.probe().await;
    assert_eq!(probe.items.len(), count);
    assert!(!probe.resync);
    for (n, item) in probe.items.iter().enumerate() {
        assert_eq!(item.detail, format!("l{n}"));
    }
    assert!(f.probe().await.items.is_empty());
}

#[tokio::test]
async fn test_issues_feed_pages_by_link_header() {
    let (mut f, server) = started().await;
    for number in 1..=40 {
        server.add_issue(FakeIssue {
            repo: "owner/repo".to_string(),
            number,
            ..FakeIssue::default()
        });
    }
    assert_eq!(f.probe().await.items.len(), 40);
}

#[tokio::test]
async fn test_paging_stops_at_limit_and_reports_gap() {
    let (mut f, server) = started().await;
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakeIssue::default()
    });
    f.probe().await;
    for n in 0..(MAX_FEED_PAGES * 30 + 10) {
        server.edit_issue_as("x", "owner/repo", 1, |i| {
            i.meta.labels = vec![format!("l{n}")];
        });
        server.sleep(MINUTE_MS);
    }
    let (_, before, _) = server.counts();
    let probe = f.probe().await;
    assert!(probe.resync);
    let (_, after, _) = server.counts();
    assert!(after - before <= 2 * MAX_FEED_PAGES + 5);
    let next = f.probe().await;
    assert!(!next.resync && next.items.is_empty());
}

#[tokio::test]
async fn test_item_shown_late_is_still_new_and_only_once() {
    let (mut f, server) = started().await;
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakeIssue::default()
    });
    f.probe().await;
    server.hold();
    server.edit_issue_as("late", "owner/repo", 1, |i| {
        i.meta.labels = vec!["held".to_string()];
    });
    server.release();
    server.hold();
    server.edit_issue_as("late", "owner/repo", 1, |i| {
        i.comments = vec![FakeComment {
            id: 9000,
            author: "late".to_string(),
            body: "held".to_string(),
            ..FakeComment::default()
        }];
    });
    server.release();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 2,
        ..FakePull::default()
    });
    server.edit("owner/repo", 2, |p| p.title = "newer".to_string());
    let first = actions(&f.probe().await);
    server.hold();
    server.edit_issue_as("x", "owner/repo", 1, |i| {
        i.meta.labels = vec!["held".to_string(), "second".to_string()];
    });
    server.edit("owner/repo", 2, |p| p.title = "newest".to_string());
    let second = actions(&f.probe().await);
    server.release();
    let third = actions(&f.probe().await);
    assert!(first.iter().any(|s| s == "1 commented late"));
    assert!(!second.iter().any(|s| s == "1 labeled x"));
    assert!(third.iter().any(|s| s == "1 labeled x"));
    assert!(f.probe().await.items.is_empty());
}

#[tokio::test]
async fn test_cursor_ages_its_seen_items_out() {
    let (mut f, server) = started().await;
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakeIssue::default()
    });
    f.probe().await;
    server.edit_issue_as("x", "owner/repo", 1, |i| {
        i.meta.labels = vec!["a".to_string()];
    });
    f.probe().await;
    let seen = f.rows["events"].cursor.seen.len();
    server.sleep(2 * FEED_OVERLAP_MS);
    server.edit_issue_as("x", "owner/repo", 1, |i| {
        i.meta.labels = vec!["b".to_string()];
    });
    f.probe().await;
    let got = f.rows["events"].cursor.seen.len();
    assert!(seen > 0 && got <= 2);
}

#[tokio::test]
async fn test_edited_comment_is_no_new_comment() {
    let (mut f, server) = started().await;
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 1,
        ..FakeIssue::default()
    });
    server.edit_issue_as("x", "owner/repo", 1, |i| {
        i.comments = vec![FakeComment {
            id: 50,
            author: "x".to_string(),
            body: "first".to_string(),
            ..FakeComment::default()
        }];
    });
    f.probe().await;
    server.sleep(2 * FEED_OVERLAP_MS);
    server.edit_comment("owner/repo", 50, "edited");
    assert!(f.probe().await.items.is_empty());
}

#[tokio::test]
async fn test_inline_comments_name_their_pr() {
    let (mut f, server) = started().await;
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 3,
        ..FakePull::default()
    });
    f.probe().await;
    server.edit_as("x", "owner/repo", 3, |p| {
        p.reviews = vec![FakeComment {
            id: 1,
            author: "x".to_string(),
            state: "COMMENTED".to_string(),
            inline: vec![FakeComment {
                id: 60,
                author: "x".to_string(),
                body: "nit".to_string(),
                ..FakeComment::default()
            }],
            ..FakeComment::default()
        }];
    });
    let probe = f.probe().await;
    assert_eq!(probe.items.len(), 1);
    assert_eq!(probe.items[0].action, GitHubAction::ReviewCommented);
    assert_eq!(probe.items[0].number, 3);
    assert_eq!(probe.items[0].kind, GitHubKind::Pr);
}

#[tokio::test]
async fn test_default_branch_feed_honours_poll_interval() {
    let server = FakeGitHub::new();
    let mut f = Feeder::new(&server);
    server.set_poll_interval(300);
    f.probe().await;
    server.set_main("owner/repo", "moved");
    server.advance_clock(MINUTE_MS);
    assert!(!f.probe().await.moved);
    server.advance_clock(5 * MINUTE_MS);
    let probe = f.probe().await;
    assert!(probe.moved && probe.main == "moved");
}

#[tokio::test]
async fn test_interval_shorter_than_pass_changes_nothing() {
    let server = FakeGitHub::new();
    let mut f = Feeder::new(&server);
    server.set_poll_interval(60);
    f.probe().await;
    server.set_main("owner/repo", "moved");
    server.advance_clock(SECOND_MS);
    assert!(f.probe().await.moved);
}

#[tokio::test]
async fn test_mention_reads_as_who_wrote_it() {
    let (mut f, server) = started().await;
    server.add_issue(FakeIssue {
        repo: "owner/repo".to_string(),
        number: 1,
        author: "reporter".to_string(),
        ..FakeIssue::default()
    });
    f.probe().await;
    server.edit_issue_as("x", "owner/repo", 1, |i| {
        i.comments = vec![FakeComment {
            id: 70,
            author: "commenter".to_string(),
            body: "@owner-account".to_string(),
            ..FakeComment::default()
        }];
    });
    server.mention("owner/repo", 1, "owner-account");
    server.mention("owner/repo", 1, "someone-else");
    let probe = f.probe().await;
    assert_eq!(
        actions(&probe),
        vec!["1 commented commenter", "1 mentioned commenter"]
    );
    assert!(probe.items[1].outside);
    server.sleep(MINUTE_MS);
    server.mention("owner/repo", 1, "owner-account");
    assert_eq!(actions(&f.probe().await), vec!["1 mentioned reporter"]);
}

#[test]
fn test_parse_keeps_what_real_event_carries() {
    let data = br#"[{"id":34865516769,"event":"assigned","actor":{"login":"gigamans442"},"assignee":{"login":"gigamans442"},"assigner":{"login":"github-actions[bot]"},"created_at":"2026-11-02T01:17:37Z","issue":{"number":6680,"html_url":"https://github.com/o/r/issues/6680","title":"t","user":{"login":"gigamans442"},"state":"open","labels":[],"assignees":[]}},
{"id":34865395132,"event":"labeled","actor":{"login":"ludovic111"},"label":{"name":"run-parity","color":"5319E7"},"created_at":"2026-11-02T01:15:03Z","issue":{"number":6503,"html_url":"https://github.com/o/r/pull/6503","pull_request":{"url":"u","merged_at":null},"user":{"login":"ludovic111"},"state":"open"}},
{"id":34864962794,"event":"review_requested","actor":{"login":"wxundup"},"review_requester":{"login":"wxundup"},"requested_team":{"slug":"core"},"created_at":"2026-11-02T01:06:03Z","issue":{"number":6670,"user":{"login":"wxundup"},"pull_request":{}}},
{"id":34864992644,"event":"subscribed","actor":{"login":"apeirs"},"created_at":"2026-11-02T01:06:40Z","issue":{"number":6667,"user":null}}]"#;
    let entries = parse_events(data, "o/r", "me").unwrap();
    assert_eq!(entries.len(), 4);
    let assigned = entries[0].item.as_ref().unwrap();
    let labeled = entries[1].item.as_ref().unwrap();
    let team = entries[2].item.as_ref().unwrap();
    assert!(entries[3].item.is_none());
    assert_eq!(assigned.actor, "github-actions[bot]");
    assert_eq!(assigned.detail, "gigamans442");
    assert_eq!(assigned.kind, GitHubKind::Issue);
    assert_eq!(labeled.detail, "run-parity");
    assert_eq!(labeled.kind, GitHubKind::Pr);
    assert!(labeled.outside);
    assert_eq!(team.detail, "core");
    assert!(entries[0].key.starts_with("348"));
}
