use std::sync::Arc;

use serde_json::json;

use crate::api;
use crate::host::Host;
use crate::manifest::{
    TOPIC_ROOM_DELETED, TOPIC_SESSION_CLOSED, TOPIC_SYSTEM_PROMPT, TOPIC_WORKSPACE_PREPARE,
};
use crate::ops::PluginState;
use crate::tests::mock_host::{MockHost, call_owner, call_session};

fn extract_token_from_cmd(cmd: &str) -> String {
    let prefix = "http://x-session:";
    let start = cmd.find(prefix).unwrap() + prefix.len();
    let rest = &cmd[start..];
    let end = rest.find('@').unwrap();
    rest[..end].to_owned()
}

#[tokio::test]
async fn register_repo_refuses_second_room_and_list_repos_filters_by_room() {
    let host = MockHost::new();
    let state = PluginState::new();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_a", "pr_events": false }),
    )
    .await
    .unwrap();
    let err = call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_b", "pr_events": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("room_a"));

    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_a", "pr_events": true }),
    )
    .await
    .unwrap();
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/other", "room_id": "room_b", "pr_events": false }),
    )
    .await
    .unwrap();

    let all = call_owner(&state, &host, "list_repos", json!({})).await.unwrap();
    assert_eq!(all["repos"].as_array().unwrap().len(), 2);

    let room_a = call_session(&state, &host, ("s1", "room_a"), "list_repos", json!({}))
        .await
        .unwrap();
    let list = room_a["repos"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["repo"], "acme/widget");
    assert_eq!(list[0]["pr_events"], true);
}

#[tokio::test]
async fn workspace_prepare_clones_sets_owner_identity_and_preserves_existing_clone() {
    let host = MockHost::new();
    let state = PluginState::new();
    state.set_git_base_url(Some("http://127.0.0.1:7431".to_owned()));
    host.add_session("room_a", "ses_1", "root");
    host.set_sandbox_runtime(Some("test-box"));
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_a", "pr_events": false }),
    )
    .await
    .unwrap();

    let payload = json!({ "session_id": "ses_1", "room_id": "room_a", "session_name": "root" });
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let out = api::on_intercept(&state, h, TOPIC_WORKSPACE_PREPARE, payload.clone())
        .await
        .unwrap();
    assert_eq!(out, payload);

    let calls = host.sandbox_calls();
    assert_eq!(calls.len(), 1);
    let cmd = calls[0].1["arguments"]["command"].as_str().unwrap();
    assert!(cmd.contains("/workspace/acme/widget"));
    assert!(cmd.contains("http://x-session@127.0.0.1:7431/git/acme/widget.git"));
    assert!(cmd.contains("chmod 600 \"$HOME/.git-credentials\""));
    assert!(cmd.contains("git config --global user.name 'Owner Account'"));
    assert!(cmd.contains("git config --global user.email '42+owner-account@users.noreply.github.com'"));
    assert!(cmd.contains("safe.directory '/workspace/acme/widget'"));
    assert!(!cmd.contains("safe.directory '*'"));

    let after_else = cmd.rsplit("; else ").next().unwrap();
    assert!(after_else.contains("remote set-url origin"));
    assert!(!after_else.contains("checkout"));

    let token = extract_token_from_cmd(cmd);
    assert!(token.starts_with("ses_1."));
    assert!(!cmd.contains(&format!("{token}@127.0.0.1:7431/git/")));
}

#[tokio::test]
async fn authorize_git_http_enforces_branch_rules_and_session_close_revocation() {
    let host = MockHost::new();
    let state = PluginState::new();
    state.set_git_base_url(Some("http://127.0.0.1:7431".to_owned()));
    host.add_session("room_a", "ses_1", "root");
    host.add_session("room_a", "ses_2", "worker");
    host.set_sandbox_runtime(Some("test-box"));
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_a", "pr_events": false }),
    )
    .await
    .unwrap();
    let payload = json!({ "session_id": "ses_1", "room_id": "room_a", "session_name": "root" });
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_intercept(&state, h, TOPIC_WORKSPACE_PREPARE, payload)
        .await
        .unwrap();
    let token = extract_token_from_cmd(
        host.sandbox_calls()[0].1["arguments"]["command"]
            .as_str()
            .unwrap(),
    );

    let allow = call_owner(
        &state,
        &host,
        "authorize_git_http",
        json!({ "token": token, "repo": "acme/widget", "op": "push", "refs": ["refs/heads/root", "refs/heads/root-fix"] }),
    )
    .await
    .unwrap();
    assert_eq!(allow["status"], "allow");
    assert_eq!(allow["github_token"], "secret-token");

    for bad_ref in ["refs/heads/main", "refs/heads/worker", "refs/tags/v1"] {
        let deny = call_owner(
            &state,
            &host,
            "authorize_git_http",
            json!({ "token": token, "repo": "acme/widget", "op": "push", "refs": [bad_ref] }),
        )
        .await
        .unwrap();
        assert_eq!(deny["status"], "deny_push");
        assert!(deny["github_token"].is_null());
    }

    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_event(&state, h, TOPIC_SESSION_CLOSED, json!({ "closed": ["ses_1"] })).await.unwrap();
    let revoked = call_owner(
        &state,
        &host,
        "authorize_git_http",
        json!({ "token": token, "repo": "acme/widget", "op": "read", "refs": [] }),
    )
    .await
    .unwrap();
    assert_eq!(revoked["status"], "unauthorized");
}

#[tokio::test]
async fn room_deleted_revokes_tokens_and_prepare_failure_errors_without_token_leak() {
    let host = MockHost::new();
    let state = PluginState::new();
    state.set_git_base_url(Some("http://127.0.0.1:7431".to_owned()));
    host.add_session("room_a", "ses_1", "root");
    host.set_sandbox_runtime(Some("test-box"));
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_a", "pr_events": false }),
    )
    .await
    .unwrap();

    let payload = json!({ "session_id": "ses_1", "room_id": "room_a", "session_name": "root" });
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_intercept(&state, h, TOPIC_WORKSPACE_PREPARE, payload.clone())
        .await
        .unwrap();
    let token = extract_token_from_cmd(
        host.sandbox_calls()[0].1["arguments"]["command"]
            .as_str()
            .unwrap(),
    );

    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_event(&state, h, TOPIC_ROOM_DELETED, json!({ "room_id": "room_a" }))
        .await
        .unwrap();
    let revoked = call_owner(
        &state,
        &host,
        "authorize_git_http",
        json!({ "token": token, "repo": "acme/widget", "op": "read", "refs": [] }),
    )
    .await
    .unwrap();
    assert_eq!(revoked["status"], "unauthorized");

    host.set_sandbox_fail(Some("clone failed"));
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let err = api::on_intercept(&state, h, TOPIC_WORKSPACE_PREPARE, payload)
        .await
        .unwrap_err();
    assert_eq!(err.code, "workspace_prepare_failed");
    assert!(err.message.contains("clone failed"));
}

#[tokio::test]
async fn system_prompt_lists_room_repos_only_for_sandboxed_sessions() {
    let host = MockHost::new();
    let state = PluginState::new();
    host.add_session("room_a", "ses_1", "root");
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_a", "pr_events": false }),
    )
    .await
    .unwrap();

    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let local_out = api::on_intercept(
        &state,
        h,
        TOPIC_SYSTEM_PROMPT,
        json!({ "session_id": "ses_1", "sections": [] }),
    )
    .await
    .unwrap();
    assert!(local_out["sections"].as_array().unwrap().is_empty());

    host.set_sandbox_runtime(Some("test-box"));
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let boxed_out = api::on_intercept(
        &state,
        h,
        TOPIC_SYSTEM_PROMPT,
        json!({ "session_id": "ses_1", "sections": [] }),
    )
    .await
    .unwrap();
    let sections = boxed_out["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0]["id"], "dyna.github.repos");
    assert!(
        sections[0]["content"]
            .as_str()
            .unwrap()
            .contains("/workspace/acme/widget")
    );
}

#[tokio::test]
async fn transient_session_tree_error_preserves_token_and_empty_push_is_noop_allowed() {
    let host = MockHost::new();
    let state = PluginState::new();
    state.set_git_base_url(Some("http://127.0.0.1:7431".to_owned()));
    host.add_session("room_a", "ses_1", "root");
    host.set_sandbox_runtime(Some("test-box"));
    call_owner(
        &state,
        &host,
        "register_repo",
        json!({ "repo": "acme/widget", "room_id": "room_a", "pr_events": false }),
    )
    .await
    .unwrap();
    let payload = json!({ "session_id": "ses_1", "room_id": "room_a", "session_name": "root" });
    let h: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    api::on_intercept(&state, h, TOPIC_WORKSPACE_PREPARE, payload)
        .await
        .unwrap();
    let token = extract_token_from_cmd(
        host.sandbox_calls()[0].1["arguments"]["command"]
            .as_str()
            .unwrap(),
    );

    host.set_session_tree_fail(Some("db busy"));
    let unavailable = call_owner(
        &state,
        &host,
        "authorize_git_http",
        json!({ "token": token, "repo": "acme/widget", "op": "read", "refs": [] }),
    )
    .await
    .unwrap();
    assert_eq!(unavailable["status"], "unavailable");

    host.set_session_tree_fail(None);
    let recovered = call_owner(
        &state,
        &host,
        "authorize_git_http",
        json!({ "token": token, "repo": "acme/widget", "op": "push", "refs": [] }),
    )
    .await
    .unwrap();
    assert_eq!(recovered["status"], "allow");
}
