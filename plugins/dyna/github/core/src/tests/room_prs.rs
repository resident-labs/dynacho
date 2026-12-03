use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::client::{GitHubClient, HttpResponse};
use crate::error::GitHubError;
use crate::feeds::{FEED_ROOM_RECOVERY, MAX_FEED_PAGES};
use crate::poller::Poller;
use crate::tests::fake_github::{
    FAKE_TOKEN, FakeCheck, FakeGitHub, FakePull, InterceptTransport,
};
use crate::tests::memory_store::MemoryPollStore;
use crate::time::MINUTE_MS;
use crate::types::{PrCI, PrChangeKind, PrState};

fn status_resp(status: u16) -> HttpResponse {
    HttpResponse {
        status,
        headers: BTreeMap::new(),
        body: Vec::new(),
    }
}

fn latest_has(store: &MemoryPollStore, number: i64, kind: PrChangeKind) -> bool {
    let events = store.pr_changed_events();
    let Some(last) = events.last() else {
        return false;
    };
    last.changes
        .iter()
        .any(|c| c.pr.number == number && c.kinds.contains(&kind))
}

#[tokio::test]
async fn test_room_pr_census_and_untracked_changes() {
    let store = MemoryPollStore::new();
    store.add_room_repo("room", "owner/repo", true);
    let server = FakeGitHub::new();
    for n in 1..=101 {
        server.add(FakePull {
            repo: "owner/repo".to_string(),
            number: n,
            title: n.to_string(),
            head_branch: format!("topic-{n}"),
            author: "writer".to_string(),
            rollup: "SUCCESS".to_string(),
            ..FakePull::default()
        });
    }
    let poller = Poller::new(store.clone(), server.client());
    poller.pass().await.unwrap();
    let watches = store.watches_for("owner/repo");
    assert_eq!(watches[0].rows.len(), 101);
    assert_eq!(watches[0].rows[&101].head_branch, "topic-101");
    assert_ne!(watches[0].census_at, 0);
    assert!(store.pr_changed_events().is_empty());
    server.advance_clock(11 * MINUTE_MS);
    poller.pass().await.unwrap();
    let gql = server.counts().0;
    poller.pass().await.unwrap();
    assert_eq!(server.counts().0, gql);
    server.edit_as("writer", "owner/repo", 101, |pr| pr.draft = true);
    poller.pass().await.unwrap();
    let events = store.pr_changed_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].changes[0].pr.number, 101);
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 102,
        title: "new".to_string(),
        author: "writer".to_string(),
        rollup: "SUCCESS".to_string(),
        ..FakePull::default()
    });
    poller.pass().await.unwrap();
    assert_eq!(store.pr_changed_events().len(), 2);
    poller.pass().await.unwrap();
    assert_eq!(store.pr_changed_events().len(), 2);
}

#[tokio::test]
async fn test_untracked_room_ci_settles_once() {
    let cases = [
        ("SUCCESS", PrCI::Success),
        ("FAILURE", PrCI::Failure),
        ("CANCELLED", PrCI::Cancelled),
    ];
    for (result, want) in cases {
        let store = MemoryPollStore::new();
        store.add_room_repo("room", "owner/repo", true);
        let server = FakeGitHub::new();
        server.add(FakePull {
            repo: "owner/repo".to_string(),
            number: 1,
            author: "writer".to_string(),
            rollup: "PENDING".to_string(),
            checks: Some(vec![FakeCheck {
                name: "build".to_string(),
                status: "IN_PROGRESS".to_string(),
                ..FakeCheck::default()
            }]),
            ..FakePull::default()
        });
        let poller = Poller::new(store.clone(), server.client());
        poller.pass().await.unwrap();
        assert!(store.ci_finished_events().is_empty());
        server.edit("owner/repo", 1, |pr| {
            pr.rollup = result.to_string();
            pr.checks = Some(vec![FakeCheck {
                name: "build".to_string(),
                status: "COMPLETED".to_string(),
                conclusion: result.to_string(),
                ..FakeCheck::default()
            }]);
        });
        poller.pass().await.unwrap();
        assert_eq!(store.ci_finished_events().len(), 1);
        poller.pass().await.unwrap();
        let events = store.ci_finished_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].repo, "owner/repo");
        assert_eq!(events[0].number, 1);
        assert_eq!(events[0].result, want);
        assert!(!events[0].head.is_empty());
        assert!(events[0].session.is_empty());
        assert_eq!(store.deliveries(), 0);
    }
}

fn seed_gap_repo(store: &MemoryPollStore, server: &FakeGitHub, repo: &str) {
    store.add_room_repo("room", repo, true);
    server.add(FakePull {
        repo: repo.to_string(),
        number: 1,
        draft: true,
        ..FakePull::default()
    });
    server.add(FakePull {
        repo: repo.to_string(),
        number: 2,
        draft: true,
        ..FakePull::default()
    });
    server.edit(repo, 1, |pr| pr.meta.labels = vec!["seed".to_string()]);
}

fn trigger_events_gap(server: &FakeGitHub, repo: &str) {
    for _ in 0..=(MAX_FEED_PAGES * 30) {
        server.edit(repo, 1, |pr| pr.draft = !pr.draft);
    }
    server.add(FakePull {
        repo: repo.to_string(),
        number: 3,
        ..FakePull::default()
    });
}

#[tokio::test]
async fn test_room_pr_gap_keeps_live_events_and_retries_recovery() {
    let store = MemoryPollStore::new();
    let server = FakeGitHub::new();
    let repo = "owner/repo";
    seed_gap_repo(&store, &server, repo);
    let fail = Arc::new(AtomicBool::new(false));
    let list_attempts = Arc::new(AtomicUsize::new(0));
    let detail_attempts = Arc::new(AtomicUsize::new(0));
    let hook_active = Arc::new(AtomicBool::new(false));
    let transport = build_gap_transport(
        &server,
        (&fail, &hook_active),
        (&list_attempts, &detail_attempts),
    );
    let poller = Poller::new(store.clone(), GitHubClient::new(FAKE_TOKEN, transport));
    poller.pass().await.unwrap();
    let before = store.feeds_for(repo)["events"].cursor.at_ms;
    server.sleep(3 * MINUTE_MS);
    trigger_events_gap(&server, repo);
    fail.store(true, Ordering::SeqCst);
    hook_active.store(true, Ordering::SeqCst);
    poller.pass().await.unwrap();
    let after = store.feeds_for(repo);
    assert_eq!(list_attempts.load(Ordering::SeqCst), 3);
    assert_eq!(detail_attempts.load(Ordering::SeqCst), 3);
    assert!(after["events"].cursor.at_ms > before);
    assert_ne!(after[FEED_ROOM_RECOVERY].cursor.at_ms, 0);
    assert_eq!(
        store.pr_poll_status(repo),
        "degraded: PR list: GitHub HTTP 504; PR details: GitHub HTTP 504"
    );
    assert!(latest_has(&store, 3, PrChangeKind::Opened));
    assert!(latest_has(&store, 1, PrChangeKind::Ready));
    fail.store(false, Ordering::SeqCst);
    let transport2 = build_gap_transport(
        &server,
        (&fail, &hook_active),
        (&list_attempts, &detail_attempts),
    );
    let poller2 = Poller::new(store.clone(), GitHubClient::new(FAKE_TOKEN, transport2));
    server.edit(repo, 2, |pr| pr.head = "new-head".to_string());
    poller2.pass().await.unwrap();
    assert!(latest_has(&store, 2, PrChangeKind::Pushed));
    assert!(store.pr_poll_status(repo).is_empty());
    assert_eq!(store.feeds_for(repo)[FEED_ROOM_RECOVERY].cursor.at_ms, 0);
    assert_eq!(list_attempts.load(Ordering::SeqCst), 4);
}

fn build_gap_transport(
    server: &Arc<FakeGitHub>,
    flags: (&Arc<AtomicBool>, &Arc<AtomicBool>),
    counts: (&Arc<AtomicUsize>, &Arc<AtomicUsize>),
) -> InterceptTransport {
    let fail = Arc::clone(flags.0);
    let active = Arc::clone(flags.1);
    let list_attempts = Arc::clone(counts.0);
    let detail_attempts = Arc::clone(counts.1);
    InterceptTransport {
        inner: Arc::clone(server),
        hook: Arc::new(move |req, _| {
            if !active.load(Ordering::SeqCst) {
                return None;
            }
            let path = req.path.split('?').next().unwrap_or(&req.path);
            let failing = fail.load(Ordering::SeqCst);
            match path {
                "/graphql" if failing => {
                    detail_attempts.fetch_add(1, Ordering::SeqCst);
                    Some(Ok(status_resp(504)))
                }
                "/repos/owner/repo/pulls" => {
                    let n = list_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    if failing {
                        Some(Ok(status_resp(if n == 1 { 502 } else { 504 })))
                    } else {
                        None
                    }
                }
                "/repos/owner/repo/issues" if !failing => Some(Ok(status_resp(304))),
                _ => None,
            }
        }),
    }
}

#[tokio::test]
async fn test_room_pr_main_failure_does_not_pin_events_cursor() {
    let store = MemoryPollStore::new();
    let server = FakeGitHub::new();
    let repo = "owner/repo";
    seed_gap_repo(&store, &server, repo);
    let fail_main = Arc::new(AtomicBool::new(false));
    let fail_hook = Arc::clone(&fail_main);
    let transport = InterceptTransport {
        inner: Arc::clone(&server),
        hook: Arc::new(move |req, _| {
            let path = req.path.split('?').next().unwrap_or(&req.path);
            if fail_hook.load(Ordering::SeqCst) && path == "/repos/owner/repo/git/ref/heads/main" {
                return Some(Ok(status_resp(504)));
            }
            None
        }),
    };
    let poller = Poller::new(store.clone(), GitHubClient::new(FAKE_TOKEN, transport));
    poller.pass().await.unwrap();
    let before = store.feeds_for(repo)["events"].cursor.at_ms;
    server.sleep(3 * MINUTE_MS);
    trigger_events_gap(&server, repo);
    fail_main.store(true, Ordering::SeqCst);
    poller.pass().await.unwrap();
    assert!(store.feeds_for(repo)["events"].cursor.at_ms > before);
}

#[tokio::test]
async fn test_room_pr_census_has_page_budget() {
    let store = MemoryPollStore::new();
    for repo in ["a/b", "z/ok"] {
        store.add_room_repo(repo, repo, true);
    }
    let server = FakeGitHub::new();
    server.add(FakePull {
        repo: "a/b".to_string(),
        number: 1,
        ..FakePull::default()
    });
    server.add(FakePull {
        repo: "z/ok".to_string(),
        number: 1,
        ..FakePull::default()
    });
    let pages = Arc::new(AtomicUsize::new(0));
    let other = Arc::new(AtomicBool::new(false));
    let pages_h = Arc::clone(&pages);
    let other_h = Arc::clone(&other);
    let transport = InterceptTransport {
        inner: Arc::clone(&server),
        hook: Arc::new(move |req, _| {
            let path = req.path.split('?').next().unwrap_or(&req.path);
            if path == "/repos/z/ok/issues" {
                other_h.store(true, Ordering::SeqCst);
            }
            if path != "/repos/a/b/pulls" {
                return None;
            }
            let n = pages_h.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 100 {
                return Some(Err(GitHubError::Cancelled));
            }
            let mut headers = BTreeMap::new();
            headers.insert("Link".to_string(), format!("<{path}?page={}>; rel=\"next\"", n + 1));
            Some(Ok(HttpResponse {
                status: 200,
                headers,
                body: br#"[{"number":1,"state":"open","updated_at":"2026-11-26T23:00:00Z"}]"#
                    .to_vec(),
            }))
        }),
    };
    let poller = Poller::new(store, GitHubClient::new(FAKE_TOKEN, transport));
    poller.pass().await.unwrap();
    assert_eq!(pages.load(Ordering::SeqCst), MAX_FEED_PAGES);
    assert!(other.load(Ordering::SeqCst));
}

#[tokio::test]
async fn test_room_pr_recovery_reconciles_known_closed_pr() {
    let store = MemoryPollStore::new();
    let server = FakeGitHub::new();
    let repo = "owner/repo";
    seed_gap_repo(&store, &server, repo);
    let cache_issues = Arc::new(AtomicBool::new(false));
    let cache_hook = Arc::clone(&cache_issues);
    let transport = InterceptTransport {
        inner: Arc::clone(&server),
        hook: Arc::new(move |req, _| {
            let path = req.path.split('?').next().unwrap_or(&req.path);
            if cache_hook.load(Ordering::SeqCst) && path == "/repos/owner/repo/issues" {
                return Some(Ok(status_resp(304)));
            }
            None
        }),
    };
    let poller = Poller::new(store.clone(), GitHubClient::new(FAKE_TOKEN, transport));
    poller.pass().await.unwrap();
    server.sleep(11 * MINUTE_MS);
    server.advance_clock(11 * MINUTE_MS);
    server.edit(repo, 2, |pr| pr.state = "CLOSED".to_string());
    trigger_events_gap(&server, repo);
    cache_issues.store(true, Ordering::SeqCst);
    poller.pass().await.unwrap();
    assert_eq!(store.feeds_for(repo)[FEED_ROOM_RECOVERY].cursor.at_ms, 0);
    let poller2 = Poller::new(store.clone(), server.client());
    poller2.pass().await.unwrap();
    assert_eq!(store.watches_for(repo)[0].rows[&2].pr.state, PrState::Closed);
}

#[tokio::test]
async fn test_room_pr_census_resumes_after_page_budget() {
    let store = MemoryPollStore::new();
    let server = FakeGitHub::new();
    let repo = "owner/repo";
    store.add_room_repo("room", repo, true);
    server.add(FakePull {
        repo: repo.to_string(),
        number: 1,
        ..FakePull::default()
    });
    let last_page = Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let last_h = Arc::clone(&last_page);
        let transport = InterceptTransport {
            inner: Arc::clone(&server),
            hook: Arc::new(move |req, _| {
                let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
                if path != "/repos/owner/repo/pulls" {
                    return None;
                }
                let p = query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("page="))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                last_h.fetch_max(p, Ordering::SeqCst);
                let mut headers = BTreeMap::new();
                if p < 35 {
                    headers.insert(
                        "Link".to_string(),
                        format!("<{path}?page={}>; rel=\"next\"", p + 1),
                    );
                }
                Some(Ok(HttpResponse {
                    status: 200,
                    headers,
                    body: br#"[{"number":1,"state":"open","updated_at":"2026-11-26T23:00:00Z"}]"#
                        .to_vec(),
                }))
            }),
        };
        let poller = Poller::new(store.clone(), GitHubClient::new(FAKE_TOKEN, transport));
        poller.pass().await.unwrap();
    }
    assert!(last_page.load(Ordering::SeqCst) >= 35);
    assert_ne!(store.watches_for(repo)[0].census_at, 0);
}
