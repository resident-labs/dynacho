use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nacho_contracts::http::HttpResponse;
use nacho_contracts::topics;
use serde_json::json;

use crate::api;
use crate::host::Host;
use crate::manifest::TOPIC_TRANSFERRED;
use crate::ops::{PluginState, PrStatusRes, PrTrackRes};
use crate::repo_registry::reconcile_room_watches;
use crate::store::load_room_watches;
use crate::tests::mock_host::{MockHost, MockIssue, MockPull, call_owner, call_session};

#[tokio::test]
async fn test_responsibilities_lifecycle_hold_progress_release() {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    host.add_pull(MockPull {
        repo: "owner/repo".to_owned(),
        number: 7,
        rollup: "PENDING".to_owned(),
        ..MockPull::default()
    });
    call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_track",
        json!({ "repo": "owner/repo", "number": 7 }),
    )
    .await
    .unwrap();
    assert!(
        host.holds()
            .iter()
            .any(|h| h.action == "hold" && h.kind == "pr" && h.id == "owner/repo#7")
    );
    call_owner(&state, &host, "poll", json!({})).await.unwrap();
    host.edit_pull("owner/repo", 7, |p| p.rollup = "SUCCESS".to_owned());
    call_owner(&state, &host, "poll", json!({})).await.unwrap();
    assert!(
        host.holds()
            .iter()
            .any(|h| h.action == "progress" && h.kind == "pr" && h.id == "owner/repo#7")
    );
    host.edit_pull("owner/repo", 7, |p| p.state = "MERGED".to_owned());
    call_owner(&state, &host, "poll", json!({})).await.unwrap();
    assert!(
        host.holds()
            .iter()
            .any(|h| h.action == "release" && h.kind == "pr" && h.id == "owner/repo#7")
    );
}

#[tokio::test]
async fn test_responsibilities_transferred_updates_holder() {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    host.add_pull(MockPull {
        repo: "owner/repo".to_owned(),
        number: 8,
        ..MockPull::default()
    });
    call_session(
        &state,
        &host,
        ("child", "room1"),
        "pr_track",
        json!({ "repo": "owner/repo", "number": 8 }),
    )
    .await
    .unwrap();
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_event(
        &state,
        h,
        TOPIC_TRANSFERRED,
        json!({
            "from_session_id": "child",
            "to_session_id": "parent",
            "holds": [{ "id": "owner/repo#8", "kind": "pr" }]
        }),
    )
    .await
    .unwrap();
    let st: PrStatusRes = serde_json::from_value(
        call_owner(
            &state,
            &host,
            "pr_status",
            json!({ "repo": "owner/repo", "number": 8 }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(st.session_id, "parent");
}

#[tokio::test]
async fn test_post_notice_delivers_rendered_pr_change() {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    host.add_pull(MockPull {
        repo: "owner/repo".to_owned(),
        number: 9,
        head: "abc123456789".to_owned(),
        rollup: "PENDING".to_owned(),
        ..MockPull::default()
    });
    call_session(
        &state,
        &host,
        ("worker", "room1"),
        "pr_track",
        json!({ "repo": "owner/repo", "number": 9 }),
    )
    .await
    .unwrap();
    call_owner(&state, &host, "poll", json!({})).await.unwrap();
    host.edit_pull("owner/repo", 9, |p| p.rollup = "SUCCESS".to_owned());
    call_owner(&state, &host, "poll", json!({})).await.unwrap();
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].target_session_id, "worker");
    assert_eq!(notices[0].kind, "github");
    assert!(notices[0].wake);
    assert!(notices[0].text.contains("PR owner/repo#9: CI passed."));
    assert!(notices[0].text.contains("The checks ran on abc123456789."));
}

#[tokio::test]
async fn test_token_refreshes_on_401_and_github_updated() {
    let state = PluginState::new();
    let host = MockHost::new();
    host.set_token("old-token");
    host.add_pull(MockPull {
        repo: "owner/repo".to_owned(),
        number: 10,
        ..MockPull::default()
    });
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_h = Arc::clone(&attempts);
    let host_h = Arc::clone(&host);
    host.set_http_hook(Arc::new(move |req| {
        let auth = req.headers.get("Authorization").map(String::as_str);
        if auth == Some("Bearer old-token") {
            attempts_h.fetch_add(1, Ordering::SeqCst);
            host_h.set_token("fresh-token");
            return Some(HttpResponse {
                status: 401,
                headers: BTreeMap::new(),
                body: r#"{"message":"old-token rejected"}"#.to_owned(),
            });
        }
        None
    }));
    call_owner(
        &state,
        &host,
        "pr_track",
        json!({ "repo": "owner/repo", "number": 10, "room_id": "room1" }),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(host.cred_fetches(), 2);
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_event(&state, h, topics::GITHUB_UPDATED, json!({}))
        .await
        .unwrap();
    call_owner(&state, &host, "poll", json!({})).await.unwrap();
    assert!(host.cred_fetches() >= 3);
}

async fn seed_spoof_fixture() -> (PluginState, Arc<MockHost>) {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(&state, &host, "register_repo", json!({ "repo": "owner/repo", "room_id": "room1" }))
        .await
        .unwrap();
    host.add_session("room1", "attacker", "attacker");
    for num in [20, 21] {
        host.add_pull(MockPull {
            repo: "owner/repo".to_owned(),
            number: num,
            head_repo: "owner/repo".to_owned(),
            head_branch: "victim-branch".to_owned(),
            ..MockPull::default()
        });
    }
    host.add_issue(MockIssue { repo: "owner/repo".to_owned(), number: 22, ..MockIssue::default() });
    call_session(&state, &host, ("victim", "room1"), "pr_track", json!({ "repo": "owner/repo", "number": 20 }))
        .await
        .unwrap();
    call_session(&state, &host, ("victim", "room1"), "issue_track", json!({ "repo": "owner/repo", "number": 22 }))
        .await
        .unwrap();
    (state, host)
}

#[tokio::test]
async fn test_link_calls_block_managed_and_subtree_session_spoofing() {
    let (state, host) = seed_spoof_fixture().await;
    assert_eq!(
        call_session(&state, &host, ("attacker", "room1"), "pr_untrack", json!({ "repo": "owner/repo", "number": 20, "managed_sessions": ["victim"] }))
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        call_session(&state, &host, ("attacker", "room1"), "issue_untrack", json!({ "repo": "owner/repo", "number": 22, "managed_sessions": ["victim"] }))
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        call_session(&state, &host, ("attacker", "room1"), "pr_open", json!({ "repo": "owner/repo", "title": "Spoof", "base": "main", "head": "victim-branch" }))
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    let tracked: PrTrackRes = serde_json::from_value(
        call_session(
            &state,
            &host,
            ("attacker", "room1"),
            "pr_track",
            json!({ "repo": "owner/repo", "number": 21 }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(tracked.head_branch, "victim-branch");
}

#[tokio::test]
async fn test_client_quota_state_persists_across_calls() {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(&state, &host, "register_repo", json!({ "repo": "owner/repo", "room_id": "room1" }))
        .await
        .unwrap();
    let pulls31_hits = Arc::new(AtomicUsize::new(0));
    let pulls31_h = Arc::clone(&pulls31_hits);
    let reset_sec = (host.now_ms() / 1000 + 3600).to_string();
    host.set_http_hook(Arc::new(move |req| {
        if req.url.ends_with("/repos/owner/repo/pulls/30") {
            let mut headers = BTreeMap::new();
            headers.insert("X-RateLimit-Limit".to_owned(), "5000".to_owned());
            headers.insert("X-RateLimit-Remaining".to_owned(), "1".to_owned());
            headers.insert("X-RateLimit-Reset".to_owned(), reset_sec.clone());
            let body = json!({
                "number": 30, "state": "open", "draft": false, "title": "Quota test",
                "html_url": "https://github.com/owner/repo/pull/30", "user": { "login": "alice" },
                "head": { "sha": "abc123", "ref": "feat", "repo": { "full_name": "owner/repo" } },
                "base": { "repo": { "full_name": "owner/repo" } }
            });
            return Some(HttpResponse { status: 200, headers, body: body.to_string() });
        }
        if req.url.ends_with("/repos/owner/repo/pulls/31") {
            pulls31_h.fetch_add(1, Ordering::SeqCst);
        }
        None
    }));
    call_owner(&state, &host, "pr_track", json!({ "repo": "owner/repo", "number": 30, "room_id": "room1" }))
        .await
        .unwrap();
    let err = call_session(&state, &host, ("worker", "room1"), "pr_track", json!({ "repo": "owner/repo", "number": 31 }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "github_quota");
    assert_eq!(pulls31_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_graphql_200_error_redacts_token() {
    let state = PluginState::new();
    let host = MockHost::new();
    host.set_token("ghp_secret_graphql_token_999");
    host.set_http_hook(Arc::new(move |req| {
        if req.url.ends_with("/graphql") {
            return Some(HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: r#"{"errors":[{"message":"failed using ghp_secret_graphql_token_999"}]}"#
                    .to_owned(),
            });
        }
        None
    }));
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let (_, client) = state.client(h);
    let err = client.read("owner/repo", &[40]).await.unwrap_err().to_string();
    assert!(err.contains("***"), "expected redaction in {err}");
    assert!(!err.contains("ghp_secret_graphql_token_999"), "token leaked in {err}");
}

#[tokio::test]
async fn test_mount_reconcile_restores_missing_watch_and_drops_orphans() {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/watched", "room_id": "room1", "pr_events": true }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/quiet", "room_id": "room1" }),
    )
    .await
    .unwrap();
    host.raw_put(
        "dyna.github",
        "room_watches",
        json!({ "owner/gone": [{ "room": "room1", "repo": "owner/gone", "census_at": 0 }] }),
    );
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;

    reconcile_room_watches(&*h).await;

    let watches = load_room_watches(&*h).await.unwrap();
    assert_eq!(watches.keys().collect::<Vec<_>>(), ["owner/watched"]);
    assert_eq!(watches["owner/watched"][0].room, "room1");
}

#[tokio::test]
async fn test_watches_follow_the_registered_room() {
    let state = PluginState::new();
    let host = MockHost::new();
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1", "pr_events": true }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "unregister_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room2", "pr_events": true }),
    )
    .await
    .unwrap();

    let watches = load_room_watches(&*h).await.unwrap();
    let rooms: Vec<&str> = watches["owner/repo"].iter().map(|w| w.room.as_str()).collect();
    assert_eq!(rooms, ["room2"]);

    host.raw_put(
        "dyna.github",
        "room_watches",
        json!({ "owner/repo": [{ "room": "room1", "repo": "owner/repo", "census_at": 0 }] }),
    );
    reconcile_room_watches(&*h).await;

    let watches = load_room_watches(&*h).await.unwrap();
    let rooms: Vec<&str> = watches["owner/repo"].iter().map(|w| w.room.as_str()).collect();
    assert_eq!(rooms, ["room2"]);
}

#[tokio::test]
async fn test_unregister_old_room_does_not_remove_reassigned_repo_or_watch() {
    let state = PluginState::new();
    let host = MockHost::new();
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1", "pr_events": true }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "unregister_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room2", "pr_events": true }),
    )
    .await
    .unwrap();

    let err = call_owner(
        &state,
        &host,
        "unregister_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "conflict");

    let list = call_owner(&state, &host, "list_repos", json!({ "room_id": "room2" }))
        .await
        .unwrap();
    let repos = list["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["repo"], "owner/repo");
    assert_eq!(repos[0]["pr_events"], true);
    let watches = load_room_watches(&*h).await.unwrap();
    assert_eq!(watches["owner/repo"].len(), 1);
    assert_eq!(watches["owner/repo"][0].room, "room2");
}

#[tokio::test]
async fn test_register_omitted_pr_events_preserves_existing_and_case_insensitive_key() {
    let state = PluginState::new();
    let host = MockHost::new();
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "Owner/Repo", "room_id": "room1", "pr_events": true }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1" }),
    )
    .await
    .unwrap();

    let list = call_owner(&state, &host, "list_repos", json!({ "room_id": "room1" }))
        .await
        .unwrap();
    let repos = list["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["repo"], "Owner/Repo");
    assert_eq!(repos[0]["pr_events"], true);
    let watches = load_room_watches(&*h).await.unwrap();
    assert_eq!(watches["Owner/Repo"].len(), 1);

    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "owner/repo", "room_id": "room1", "pr_events": false }),
    )
    .await
    .unwrap();
    let list = call_owner(&state, &host, "list_repos", json!({ "room_id": "room1" }))
        .await
        .unwrap();
    let repos = list["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["repo"], "Owner/Repo");
    assert_eq!(repos[0]["pr_events"], false);
    assert!(load_room_watches(&*h).await.unwrap().is_empty());
}

#[tokio::test]
async fn test_set_repo_pr_events_updates_watch_and_rejects_session_or_wrong_room() {
    let state = PluginState::new();
    let host = MockHost::new();
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "Owner/Repo", "room_id": "room1" }),
    )
    .await
    .unwrap();

    let forbidden = call_session(
        &state,
        &host,
        ("s1", "room1"),
        "set_repo_pr_events",
        json!({ "repo": "Owner/Repo", "room_id": "room1", "pr_events": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(forbidden.code, "forbidden");

    call_owner(
        &state,
        &host,
        "set_repo_pr_events",
        json!({ "repo": "Owner/Repo", "room_id": "room1", "pr_events": true }),
    )
    .await
    .unwrap();
    let watches = load_room_watches(&*h).await.unwrap();
    assert_eq!(watches["Owner/Repo"][0].room, "room1");

    let blank = call_owner(
        &state,
        &host,
        "set_repo_pr_events",
        json!({ "repo": "Owner/Repo", "room_id": "   ", "pr_events": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(blank.code, "invalid");

    let conflict = call_owner(
        &state,
        &host,
        "set_repo_pr_events",
        json!({ "repo": "Owner/Repo", "room_id": "room2", "pr_events": false }),
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.code, "conflict");
}

#[tokio::test]
async fn test_set_repo_pr_events_returns_not_found_without_recreating_removed_repo() {
    let state = PluginState::new();
    let host = MockHost::new();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "Owner/Repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "unregister_repo",
        json!({ "repo": "Owner/Repo", "room_id": "room1" }),
    )
    .await
    .unwrap();
    let missing = call_owner(
        &state,
        &host,
        "set_repo_pr_events",
        json!({ "repo": "Owner/Repo", "room_id": "room1", "pr_events": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code, "not_found");
    let list = call_owner(&state, &host, "list_repos", json!({})).await.unwrap();
    assert!(list["repos"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_exact_key_mutations_do_not_touch_other_legacy_spelling() {
    let state = PluginState::new();
    let host = MockHost::new();
    host.raw_put(
        "dyna.github",
        "repos",
        json!({
            "Owner/Repo": { "repo": "Owner/Repo", "room_id": "room1", "registration": "reg_1", "pr_events": false },
            "owner/repo": { "repo": "owner/repo", "room_id": "room1", "registration": "reg_2", "pr_events": false }
        }),
    );

    let toggle = json!({ "repo": "owner/repo", "room_id": "room1", "pr_events": true });
    let remove = json!({ "repo": "owner/repo", "room_id": "room1" });
    call_owner(&state, &host, "set_repo_pr_events", toggle.clone())
        .await
        .unwrap();
    let list = call_owner(&state, &host, "list_repos", json!({ "room_id": "room1" }))
        .await
        .unwrap();
    let repos = list["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 2);
    assert_eq!(repos[0]["repo"], "Owner/Repo");
    assert_eq!(repos[0]["pr_events"], false);
    assert_eq!(repos[1]["repo"], "owner/repo");
    assert_eq!(repos[1]["pr_events"], true);

    call_owner(&state, &host, "unregister_repo", remove.clone())
        .await
        .unwrap();
    call_owner(&state, &host, "unregister_repo", remove)
        .await
        .unwrap();
    let stale = call_owner(&state, &host, "set_repo_pr_events", toggle)
        .await
        .unwrap_err();
    assert_eq!(stale.code, "not_found");

    let list = call_owner(&state, &host, "list_repos", json!({ "room_id": "room1" }))
        .await
        .unwrap();
    let repos = list["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["repo"], "Owner/Repo");
    assert_eq!(repos[0]["pr_events"], false);
}
