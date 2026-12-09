use std::collections::BTreeSet;

use nacho_contracts::services;
use nacho_contracts::tools::ListToolsRes;
use nacho_kernel::Payload;
use serde_json::json;

use super::*;

const ALLOWED_SESSION_TOOLS: &[&str] = &[
    "run_command",
    "code_exec",
    "job",
    "post",
    "push",
    "checkout",
    "session",
    "history",
    "op",
    "profile",
    "skill",
    "model_usage",
    "hostexec",
    "github_whoami",
    "github_get_file",
    "github_list_prs",
    "github_read_pr",
    "github_list_issues",
    "github_read_issue",
    "github_create_pr",
    "github_create_issue",
    "github_comment_issue",
    "github_merge_pr",
];

fn allowed_set() -> BTreeSet<&'static str> {
    ALLOWED_SESSION_TOOLS.iter().copied().collect()
}

async fn list_session_tools(host: &DynachoHost, session_id: &str) -> Vec<String> {
    let res: ListToolsRes = host
        .kernel
        .call_service(
            services::TOOLS,
            "list_defs",
            Payload::json(&json!({ "session_id": session_id })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    res.tools.into_iter().map(|t| t.name).collect()
}

fn assert_tools_allowed(runtime_label: &str, names: &[String]) {
    assert!(!names.is_empty(), "{runtime_label}: tool list was empty");
    let allowed = allowed_set();
    let mut seen = BTreeSet::new();
    let mut dupes = Vec::new();
    let mut unexpected = Vec::new();
    for name in names {
        if !seen.insert(name.as_str()) {
            dupes.push(name.as_str());
        }
        if !allowed.contains(name.as_str()) {
            unexpected.push(name.as_str());
        }
    }
    assert!(
        dupes.is_empty(),
        "{runtime_label}: duplicate tools {dupes:?}"
    );
    assert!(
        unexpected.is_empty(),
        "{runtime_label}: unexpected tools outside allowlist {unexpected:?} (all: {names:?})"
    );
}

#[tokio::test]
async fn room_session_exposes_exactly_the_dyna_tool_set() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));
    create_smoke_profile(&router).await;
    let (status, room) = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_rooms",
        "create_room",
        json!({"name": "tool-inventory", "root_profile": "smoke"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{room}");
    let session_id = room["root_session"]["id"].as_str().unwrap();
    let names = list_session_tools(&host, session_id).await;
    assert!(
        host.kernel
            .status()
            .active_services
            .iter()
            .any(|service| service == services::GITHUB),
        "upstream nacho.github service should be active"
    );
    assert_tools_allowed("local room session", &names);
    assert_eq!(
        names.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        allowed_set()
    );
    host.shutdown().await;
}
