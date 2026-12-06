use super::*;
use crate::github_poll::PollGithubRes;
use crate::manifest::{GITHUB_POLL_TIMER_ID, TOPIC_GITHUB_POLL};

fn seed_room_repo(host: &MockHost, room_id: &str, repo: &str, pr_events: bool) {
    let mut rooms = host.rooms.lock().unwrap();
    if !rooms.iter().any(|r| r["id"] == room_id) {
        rooms.push(json!({ "id": room_id, "name": room_id, "paused": false }));
    }
    host.room_repos
        .lock()
        .unwrap()
        .entry(room_id.to_owned())
        .or_default()
        .push(json!({ "repo": repo, "room_id": room_id, "pr_events": pr_events }));
}

fn pr_json(number: u64, title: &str, state: &str, meta: (bool, bool, &str)) -> Value {
    let (draft, merged, head_sha) = meta;
    json!({
        "number": number,
        "title": title,
        "state": state,
        "draft": draft,
        "merged": merged,
        "html_url": format!("https://github.com/org/repo/pull/{number}"),
        "head": format!("branch-{number}"),
        "head_sha": head_sha,
        "base": "main",
        "author": "alice",
        "labels": ["ci"],
    })
}

fn issue_json(number: u64, title: &str, state: &str, labels: &[&str]) -> Value {
    json!({
        "number": number,
        "title": title,
        "state": state,
        "html_url": format!("https://github.com/org/repo/issues/{number}"),
        "author": "bob",
        "labels": labels,
    })
}

fn poll(host: &MockHost) -> PollGithubRes {
    decode(call(host, "poll_github", Value::Null).unwrap()).unwrap()
}

fn watch_all_github_events(host: &MockHost) {
    call(
        host,
        "add",
        json!({
            "scope": "room",
            "room_id": "r1",
            "on": [
                "pr.opened",
                "pr.updated",
                "pr.merged",
                "pr.closed",
                "issue.opened",
                "issue.updated",
                "issue.closed"
            ],
            "wake": "worker"
        }),
    )
    .unwrap();
}

#[test]
fn skips_polling_when_nothing_watches_github() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    seed_room_repo(&host, "r1", "org/repo", false);

    let res = poll(&host);
    assert_eq!(res, PollGithubRes::default());
    assert!(host.gh_calls.lock().unwrap().is_empty());
    assert!(
        host.cancelled_timers
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == GITHUB_POLL_TIMER_ID)
    );
}

#[test]
fn baseline_seed_emits_nothing_and_pr_lifecycle_events_wake() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    seed_room_repo(&host, "r1", "org/repo", true);
    watch_all_github_events(&host);
    assert!(host.timers().iter().any(|t| {
        t.timer_id.as_deref() == Some(GITHUB_POLL_TIMER_ID) && t.topic == TOPIC_GITHUB_POLL
    }));

    host.gh_prs.lock().unwrap().insert(
        "org/repo".to_owned(),
        vec![
            pr_json(1, "Existing PR", "open", (false, false, "sha1")),
            pr_json(2, "Will close", "open", (false, false, "sha2")),
        ],
    );
    let seed = poll(&host);
    assert_eq!((seed.repos_polled, seed.seeded, seed.events_emitted), (1, 1, 0));
    assert!(host.notices().is_empty());

    host.gh_prs.lock().unwrap().insert(
        "org/repo".to_owned(),
        vec![
            pr_json(1, "Existing PR renamed", "open", (true, false, "sha1b")),
            pr_json(2, "Will close", "closed", (false, false, "sha2")),
            pr_json(3, "New PR", "open", (false, false, "sha3")),
        ],
    );
    let second = poll(&host);
    assert_eq!((second.repos_polled, second.seeded, second.events_emitted), (1, 0, 3));
    let notices: Vec<String> = host.notices().into_iter().map(|(_, _, text)| text).collect();
    assert!(notices.iter().any(|t| t.contains("pr.updated") && t.contains("PR #1")));
    assert!(notices.iter().any(|t| t.contains("pr.closed") && t.contains("PR #2")));
    assert!(notices.iter().any(|t| t.contains("pr.opened") && t.contains("PR #3")));

    host.notices.lock().unwrap().clear();
    host.gh_prs.lock().unwrap().insert(
        "org/repo".to_owned(),
        vec![
            pr_json(1, "Existing PR renamed", "closed", (false, true, "sha1b")),
            pr_json(2, "Will close", "closed", (false, false, "sha2")),
            pr_json(3, "New PR", "open", (false, false, "sha3")),
        ],
    );
    assert_eq!(poll(&host).events_emitted, 1);
    assert!(host.notices()[0].2.contains("pr.merged"));
}

#[test]
fn issue_lifecycle_events_emit_on_open_update_and_close() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    seed_room_repo(&host, "r1", "org/repo", true);
    watch_all_github_events(&host);

    host.gh_issues.lock().unwrap().insert(
        "org/repo".to_owned(),
        vec![issue_json(10, "Existing issue", "open", &["bug"])],
    );
    assert_eq!(poll(&host).seeded, 1);

    host.gh_issues.lock().unwrap().insert(
        "org/repo".to_owned(),
        vec![
            issue_json(10, "Existing issue", "closed", &["bug"]),
            issue_json(11, "New issue", "open", &["enhancement"]),
        ],
    );
    assert_eq!(poll(&host).events_emitted, 2);
    let notices: Vec<String> = host.notices().into_iter().map(|(_, _, text)| text).collect();
    assert!(notices.iter().any(|t| t.contains("issue.closed") && t.contains("issue #10")));
    assert!(notices.iter().any(|t| t.contains("issue.opened") && t.contains("issue #11")));
}

#[test]
fn where_filters_match_repo_number_and_label() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    seed_room_repo(&host, "r1", "org/alpha", false);
    seed_room_repo(&host, "r1", "org/beta", false);

    call(
        &host,
        "add",
        json!({
            "scope": "room",
            "room_id": "r1",
            "on": ["issue.opened"],
            "where": ["repo=org/alpha", "number=42", "label=urgent"],
            "wake": "worker"
        }),
    )
    .unwrap();
    let _ = poll(&host);

    host.gh_issues.lock().unwrap().insert(
        "org/alpha".to_owned(),
        vec![
            issue_json(41, "Wrong number", "open", &["urgent"]),
            issue_json(42, "Target issue", "open", &["urgent", "bug"]),
        ],
    );
    host.gh_issues.lock().unwrap().insert(
        "org/beta".to_owned(),
        vec![issue_json(42, "Wrong repo", "open", &["urgent"])],
    );

    let res = poll(&host);
    assert_eq!((res.repos_polled, res.events_emitted), (2, 3));
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].2.contains("org/alpha issue #42: Target issue"));
}

#[test]
fn github_errors_preserve_snapshot_and_recover_on_next_poll() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    seed_room_repo(&host, "r1", "org/repo", true);
    watch_all_github_events(&host);

    host.gh_prs.lock().unwrap().insert(
        "org/repo".to_owned(),
        vec![pr_json(1, "Init", "open", (false, false, "s1"))],
    );
    assert_eq!(poll(&host).seeded, 1);

    *host.gh_error.lock().unwrap() = Some("rate limit exceeded".to_owned());
    let failed = poll(&host);
    assert_eq!((failed.errors, failed.repos_polled), (1, 0));
    assert!(host.notices().is_empty());

    *host.gh_error.lock().unwrap() = None;
    host.gh_prs.lock().unwrap().insert(
        "org/repo".to_owned(),
        vec![
            pr_json(1, "Init", "open", (false, false, "s1")),
            pr_json(2, "After outage", "open", (false, false, "s2")),
        ],
    );
    let recovered = poll(&host);
    assert_eq!((recovered.errors, recovered.seeded, recovered.events_emitted), (0, 0, 1));
    assert!(host.notices()[0].2.contains("PR #2: After outage"));
}
