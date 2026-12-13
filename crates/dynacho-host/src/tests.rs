#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use nacho_contracts::tools::{InvokeToolReq, ListToolsReq};
use nacho_kernel::{Payload, PluginState};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::boot::DynachoHost;
use crate::config::{
    ConfigError, HostFileConfig, PluginsConfig, ResolvedConfig, ServeArgs, validate_bind_security,
};
use crate::http::{ServeError, build_router, serve_with_shutdown};

const EXPECTED_DYNA_AND_COMPUTE_PLUGINS: &[&str] = &[
    "dyna.accounts",
    "dyna.provider-pool",
    "dyna.model-usage",
    "dyna.model-pool",
    "dyna.responsibilities",
    "dyna.profiles",
    "nacho.runtime.cloudflare",
    "dyna.runtime-boat",
    "dyna.runtime-incus",
    "nacho.file-store-local",
    "nacho.media-viewer",
    "dyna.office-preview",
    "dyna.acp-agent",
    "dyna.marketplace",
    "dyna.machines",
    "dyna.connect",
    "dyna.rooms",
    "dyna.jobs",
    "dyna.ops",
    "dyna.machine-tools",
    "dyna.subscriptions",
    "dyna.workflows",
    "dyna.goals",
    "dyna.agents-md",
    "dyna.context",
    "dyna.skills",
    "dyna.prompt-diff",
    "dyna.owner",
];

const EXPECTED_NACHO_PLUGINS: &[&str] = &[
    "nacho.host.env-local",
    "nacho.host.exec-local-wasm",
    "nacho.host.http-local",
    "nacho.host.kernel-control",
    "nacho.host.storage-sqlite",
    "nacho.host.timer-local",
    "nacho.host.workspace-local",
    "nacho.session-log",
    "nacho.llm",
    "nacho.codemode",
    "nacho.compute.registry",
    "nacho.projects",
    "nacho.tools.core",
    "nacho.commands",
    "nacho.durable-loop",
    "nacho.ui-registry",
    "nacho.catalog.models-dev",
    "nacho.accounts",
    "nacho.github",
    "nacho.runtime.registry",
    "nacho.runtime.local",
    "nacho.ui.theme-obsidian",
    "nacho.ui.shell",
    "nacho.rpc-acp",
];

fn sample_full_toml() -> &'static str {
    r#"
[host]
bind = "127.0.0.1:7421"
data_dir = "/tmp/dynacho-test"

[plugins.rooms]
deliver_workspace_attachments = true

[plugins.checkins]
stall_ms = 600000
checkin_interval_ms = 1800000
escalate_ms = 3600000
tick_interval_ms = 60000

[plugins.context]
owner_utc_offset_minutes = -360
max_depth = 3

[plugins.agents_md]
extra_paths = ["/etc/dynacho/AGENTS.md"]
max_bytes_per_file = 16384

[plugins.model_pool]
db_path = "/tmp/dynacho-test/custom-pool.sqlite"
"#
}

#[test]
fn empty_toml_sets_no_plugin_values() {
    let cfg = HostFileConfig::from_toml_str("").unwrap();
    assert!(cfg.plugins.rooms.remote_runtime.is_none());
    assert!(!cfg.plugins.rooms.deliver_workspace_attachments);
    assert!(cfg.host.bind.is_none());
    assert!(cfg.host.data_dir.is_none());
}

#[test]
fn full_toml_parses_all_plugin_sections() {
    let cfg = HostFileConfig::from_toml_str(sample_full_toml()).unwrap();
    assert_eq!(cfg.host.bind.as_deref(), Some("127.0.0.1:7421"));
    assert_eq!(cfg.plugins.rooms.remote_runtime.as_deref(), None);
    assert!(cfg.plugins.rooms.deliver_workspace_attachments);
    assert!(json!(cfg.plugins.rooms.to_mount_payload(0)).get("deliver_workspace_attachments").is_none());
    assert_eq!(cfg.plugins.checkins.stall_ms, 600_000);
    assert_eq!(cfg.plugins.context.owner_utc_offset_minutes, -360);
    assert_eq!(cfg.plugins.context.max_depth, 3);
    assert_eq!(cfg.plugins.agents_md.max_bytes_per_file, 16_384);
    assert_eq!(
        cfg.plugins
            .model_pool
            .db_path
            .as_ref()
            .and_then(|p| p.to_str()),
        Some("/tmp/dynacho-test/custom-pool.sqlite")
    );
}

#[test]
fn non_loopback_bind_requires_non_empty_token() {
    let all_ifaces = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 7420);
    let lan_ip = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 7420);
    let loopback_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7420);
    let loopback_v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 7420);

    assert!(matches!(
        validate_bind_security(all_ifaces, None),
        Err(ConfigError::NonLoopbackWithoutToken(_))
    ));
    assert!(matches!(
        validate_bind_security(all_ifaces, Some("   ")),
        Err(ConfigError::NonLoopbackWithoutToken(_))
    ));
    assert!(matches!(
        validate_bind_security(lan_ip, None),
        Err(ConfigError::NonLoopbackWithoutToken(_))
    ));
    assert!(validate_bind_security(all_ifaces, Some("secret")).is_ok());
    assert!(validate_bind_security(loopback_v4, None).is_ok());
    assert!(validate_bind_security(loopback_v6, None).is_ok());
}

#[test]
fn cli_overrides_toml_and_env_token_works() {
    let file = HostFileConfig::from_toml_str(sample_full_toml()).unwrap();
    let args = ServeArgs::parse(&[
        "--host".to_owned(),
        "0.0.0.0".to_owned(),
        "--port".to_owned(),
        "8443".to_owned(),
        "--safe-mode".to_owned(),
    ])
    .unwrap();

    assert!(matches!(
        ResolvedConfig::resolve(&args, file.clone(), None),
        Err(ConfigError::NonLoopbackWithoutToken(_))
    ));

    let resolved = ResolvedConfig::resolve(&args, file, Some("env-secret".to_owned())).unwrap();
    assert_eq!(resolved.bind_addr, "0.0.0.0:8443".parse().unwrap());
    assert_eq!(resolved.token.as_deref(), Some("env-secret"));
    assert!(resolved.safe_mode);
}

#[tokio::test]
async fn full_kernel_boot_activates_all_plugins_and_shuts_down() {
    let plugins = PluginsConfig::default();

    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let status = host.kernel.status();

    let inactive: Vec<String> = status
        .plugins
        .iter()
        .filter(|p| p.state != PluginState::Active)
        .map(|p| format!("{}:{:?}", p.id, p.state))
        .collect();
    assert!(inactive.is_empty(), "inactive plugins: {inactive:?}");

    let active_ids: BTreeSet<&str> = status.plugins.iter().map(|p| p.id.as_str()).collect();
    let expected_ids: BTreeSet<&str> = EXPECTED_NACHO_PLUGINS
        .iter()
        .chain(EXPECTED_DYNA_AND_COMPUTE_PLUGINS)
        .copied()
        .collect();
    let missing: Vec<&&str> = expected_ids.difference(&active_ids).collect();
    let unexpected: Vec<&&str> = active_ids.difference(&expected_ids).collect();
    assert!(
        missing.is_empty() && unexpected.is_empty(),
        "missing plugins: {missing:?}, unexpected plugins: {unexpected:?}"
    );
    assert!(
        !active_ids.contains("nacho.compute.local"),
        "nacho.compute.local must stay unloaded"
    );
    let providers: nacho_contracts::compute::ListComputeProvidersRes = host
        .kernel
        .call_service(nacho_contracts::services::COMPUTE, "list", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(
        providers
            .providers
            .iter()
            .all(|provider| provider.id != "local-host"),
        "local-host compute provider must not be registered: {providers:?}"
    );

    host.shutdown().await;
    let after_ids: BTreeSet<String> = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .map(|p| p.id)
        .collect();
    for mounted_id in host.mounted_ids() {
        assert!(
            !after_ids.contains(mounted_id),
            "plugin {mounted_id} should be unloaded on shutdown"
        );
    }
}

#[tokio::test]
async fn boot_mounts_nacho_file_store_local_and_roundtrips_files() {
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();

    assert!(
        host.mounted_ids()
            .iter()
            .any(|id| id == "nacho.file-store-local")
    );
    let call = async |method: &str, body: Value| -> Value {
        host.kernel
            .call_service(
                nacho_contracts::services::FILE_STORE,
                method,
                Payload::json(&body).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap()
    };
    let stored = call(
        "put",
        json!({
            "scope_id": "room_test_1",
            "name": "note.txt",
            "mime_type": "text/plain",
            "bytes_base64": "aGVsbG8=",
        }),
    )
    .await;
    let id = stored["id"].as_str().unwrap();
    let read = call("read_bytes", json!({"id": id, "max_bytes": 1024})).await;
    assert_eq!(read["bytes_base64"], "aGVsbG8=");
    let local = call("resolve_local", json!({"id": id})).await;
    assert_eq!(
        std::fs::read(local["host_path"].as_str().unwrap()).unwrap(),
        b"hello"
    );
    let session = call(
        "resolve_for_session",
        json!({"id": id, "session_id": "session_test_1"}),
    )
    .await;
    assert_eq!(
        session,
        json!({"name": "note.txt", "mime_type": "text/plain", "size_bytes": 5})
    );
    host.shutdown().await;
}

#[tokio::test]
async fn sessions_get_rooms_session_tool_and_no_nacho_thread_or_swarm_tools() {
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();

    let listed = host
        .kernel
        .call_service("service.tools", "list_defs", Payload::empty())
        .await
        .unwrap();
    let defs: Value = listed.parse_json().unwrap();
    let names: BTreeSet<&str> = defs["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();

    assert!(names.contains("session"), "tools: {names:?}");
    for gone in [
        "delegate_task",
        "task_status",
        "task_cancel",
        "launch_thread",
        "list_threads",
        "read_thread",
        "send_to_thread",
        "wait_thread",
        "swarm_add",
        "nacho_docs",
    ] {
        assert!(!names.contains(gone), "{gone} is still offered");
    }
    let ids: BTreeSet<String> = host.kernel.status().plugins.into_iter().map(|p| p.id).collect();
    assert!(ids.contains("nacho.github"));
    for allowed in [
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
    ] {
        assert!(names.contains(allowed), "expected authorized {allowed}: {names:?}");
    }
    for hidden in [
        "github_put_file",
        "github_commit_files",
        "github_create_branch",
        "github_create_repo",
    ] {
        assert!(!names.contains(hidden), "{hidden} must stay hidden: {names:?}");
    }
    assert_github_tools_policy_across_reloads(&host).await;
    assert!(!ids.contains("nacho.orchestration") && !ids.contains("nacho.swarm"));
    assert!(!ids.contains("nacho.ui.sidebar") && !ids.contains("nacho.ui.workbench"));
    assert!(!ids.contains("nacho.plugin-devtools"));
    host.shutdown().await;
}

async fn assert_tool_disabled(
    host: &DynachoHost,
    tool_name: &str,
    arguments: Value,
    parent_call_id: Option<&str>,
) {
    let req = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: tool_name.to_owned(),
        arguments,
        parent_call_id: parent_call_id.map(str::to_owned),
    };
    let res: Value = host
        .kernel
        .call_service("service.tools", "invoke", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(res["ok"], false, "{tool_name} must fail: {res:?}");
    assert!(
        res["output"].as_str().unwrap_or_default().contains("is disabled"),
        "expected tool_disabled for {tool_name}, got: {res:?}"
    );
}

async fn assert_github_tools_policy_across_reloads(host: &DynachoHost) {
    host.kernel
        .reload_plugin(
            "nacho.github",
            Arc::new(nacho_github::GithubNativePlugin::new()),
            None,
        )
        .await
        .unwrap();
    for parent_call_id in [None, Some("call-1")] {
        let list_req = ListToolsReq {
            session_id: Some("s1".to_owned()),
            parent_call_id: parent_call_id.map(str::to_owned),
        };
        let after_reload: Value = host
            .kernel
            .call_service("service.tools", "list_defs", Payload::json(&list_req).unwrap())
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        let listed: BTreeSet<String> = after_reload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect();
        for hidden in [
            "github_put_file",
            "github_commit_files",
            "github_create_branch",
            "github_create_repo",
        ] {
            assert!(!listed.contains(hidden), "{hidden} must stay hidden after reload");
            assert_tool_disabled(host, hidden, json!({}), parent_call_id).await;
        }
        assert!(listed.contains("github_create_pr"));
    }
    assert_rooms_unload_fails_closed(host).await;
}

async fn assert_rooms_unload_fails_closed(host: &DynachoHost) {
    host.kernel.unload("dyna.rooms").await.unwrap();
    for parent_call_id in [None, Some("call-1")] {
        for tool_name in ["github_list_prs", "github_create_pr"] {
            assert_tool_disabled(
                host,
                tool_name,
                json!({ "owner": "org", "repo": "repo" }),
                parent_call_id,
            )
            .await;
        }
    }
    let rooms = dyna_rooms::DynaRoomsNativePlugin::new()
        .with_github_tool_defs(nacho_github::tool_defs());
    host.kernel
        .register_plugin(
            Arc::new(rooms) as Arc<dyn nacho_kernel::PluginInstance>,
            Payload::empty(),
        )
        .await
        .unwrap();
    let restored: Value = host
        .kernel
        .call_service("service.tools", "list_defs", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(
        restored["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"].as_str() == Some("github_create_pr")),
        "reloading dyna.rooms must restore authorized github tools"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_prunes_stale_dyna_github_tools_ext_rows() {
    let dir = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(dir.path().to_path_buf()),
        no_tunnel: true,
        ..ServeArgs::default()
    };
    let resolved = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();
    let first = DynachoHost::boot(&resolved).await.unwrap();
    for tool_name in ["github", "issue", "pr"] {
        let req = Payload::json(&json!({
            "namespace": "tools_ext",
            "key": format!("dyna.github::{tool_name}"),
            "value": {
                "plugin_id": "dyna.github",
                "service": "service.dyna_github",
                "def": { "name": tool_name, "description": "legacy github tool", "parameters": { "type": "object" } }
            }
        }))
        .unwrap();
        first.kernel.call_service("service.storage", "kv_put", req).await.unwrap();
    }
    first.shutdown().await;

    let rebooted = DynachoHost::boot(&resolved).await.unwrap();
    let kv_req = Payload::json(&json!({ "namespace": "tools_ext", "prefix": "dyna.github::" })).unwrap();
    let listed: Value = rebooted
        .kernel
        .call_service("service.storage", "kv_list", kv_req)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(
        listed["entries"].as_array().unwrap().is_empty(),
        "stale dyna.github tools_ext rows must be deleted at boot: {listed:?}"
    );
    for parent_call_id in [None, Some("call-1")] {
        let list_req = Payload::json(&ListToolsReq {
            session_id: Some("s1".to_owned()),
            parent_call_id: parent_call_id.map(str::to_owned),
        })
        .unwrap();
        let defs: Value = rebooted
            .kernel
            .call_service("service.tools", "list_defs", list_req)
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        let bad: Vec<&str> = defs["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .filter(|n| matches!(*n, "github" | "issue" | "pr" | "github_put_file" | "github_commit_files" | "github_create_branch" | "github_create_repo"))
            .collect();
        assert!(bad.is_empty(), "stale/hidden github tools must be absent: {bad:?}");
    }
    rebooted.shutdown().await;
}

#[tokio::test]
async fn sessions_get_dyna_jobs_run_command_once_and_job_tool() {
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();

    let listed = host
        .kernel
        .call_service("service.tools", "list_defs", Payload::empty())
        .await
        .unwrap();
    let defs: Value = listed.parse_json().unwrap();
    let tools = defs["tools"].as_array().unwrap();
    let run_commands: Vec<&Value> = tools
        .iter()
        .filter(|tool| tool["name"].as_str() == Some("run_command"))
        .collect();
    assert_eq!(run_commands.len(), 1, "run_command defs: {run_commands:?}");
    let desc = run_commands[0]["description"].as_str().unwrap_or("");
    assert!(
        desc.contains("30 seconds") && desc.contains("job tool"),
        "unexpected run_command description: {desc}"
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"].as_str() == Some("job"))
    );
    host.shutdown().await;
}

#[tokio::test]
async fn serve_refuses_non_loopback_without_token() {
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

    let err = serve_with_shutdown(addr, host, None, async {}).await;
    assert!(matches!(
        err,
        Err(ServeError::Config(ConfigError::NonLoopbackWithoutToken(_)))
    ));
}

#[tokio::test]
async fn bearer_auth_rejects_missing_and_wrong_token() {
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));

    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/owner/service/service.dyna_accounts/list_accounts")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let wrong = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/owner/service/service.dyna_accounts/list_accounts")
                .header(header::AUTHORIZATION, "Bearer wrong-token")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    host.shutdown().await;
}

#[tokio::test]
async fn owner_service_dispatches_to_rooms_and_model_pool() {
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));

    let accounts_resp = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_accounts",
        "list_accounts",
        json!({}),
    )
    .await;
    assert_eq!(accounts_resp.0, StatusCode::OK);
    assert_eq!(accounts_resp.1, json!({ "accounts": [] }));

    create_smoke_profile(&router).await;

    let create_resp = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_rooms",
        "create_room",
        json!({
            "name": "e2e-smoke",
            "root_name": "root",
            "root_host": "local",
            "root_profile": "smoke"
        }),
    )
    .await;
    assert_eq!(create_resp.0, StatusCode::OK);
    let room_id = create_resp.1["room"]["id"].as_str().unwrap().to_owned();
    assert!(!room_id.is_empty());

    let feed_resp = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_rooms",
        "read_feed",
        json!({ "room_id": room_id, "after_seq": 0 }),
    )
    .await;
    assert_eq!(feed_resp.0, StatusCode::OK);

    let missing_resp = send_owner_post(
        &router,
        "top-secret",
        "service.does_not_exist",
        "ping",
        json!({}),
    )
    .await;
    assert_eq!(missing_resp.0, StatusCode::NOT_FOUND);

    host.shutdown().await;
}

async fn create_smoke_profile(router: &axum::Router) {
    let resp = send_owner_post(
        router,
        "top-secret",
        "service.dyna_profiles",
        "create",
        json!({ "profile": {
            "name": "smoke",
            "provider": "openai",
            "model": "mock"
        } }),
    )
    .await;
    assert_eq!(resp.0, StatusCode::OK);
}

async fn send_owner_post(
    router: &axum::Router,
    token: &str,
    service: &str,
    method: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/owner/service/{service}/{method}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[test]
fn plugins_dir_defaults_under_the_data_dir_and_can_be_set() {
    let args = ServeArgs {
        data_dir: Some("/var/lib/dynacho".into()),
        ..ServeArgs::default()
    };
    let default = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();
    assert_eq!(default.plugins_dir, std::path::PathBuf::from("/var/lib/dynacho/plugins"));

    let file = HostFileConfig::from_toml_str("[host]\nplugins_dir = \"/srv/wasm\"\n").unwrap();
    let set = ResolvedConfig::resolve(&args, file, None).unwrap();
    assert_eq!(set.plugins_dir, std::path::PathBuf::from("/srv/wasm"));
}

#[tokio::test]
async fn a_host_without_the_wasm_ui_boots_and_does_not_have_it() {
    let dir = std::env::temp_dir().join(format!("dynacho-empty-plugins-{}", std::process::id()));
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory_with_plugins_dir(&plugins, &dir)
        .await
        .unwrap();
    let ids: Vec<String> = host.kernel.status().plugins.into_iter().map(|p| p.id).collect();
    assert!(!ids.iter().any(|id| id == "dyna.home" || id == "dyna.ui" || id == "dyna.rooms-ui"));
    assert_shell_without_room_views(&host).await;
    host.shutdown().await;
}

#[tokio::test]
async fn safe_mode_has_no_stock_conversation_fallback() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), true)
        .await
        .unwrap();
    assert_shell_without_room_views(&host).await;
    host.shutdown().await;
}

async fn assert_shell_without_room_views(host: &DynachoHost) {
    let (center_stage, surface) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let center_stage: Value = host
            .kernel
            .call_service(
                "service.ui.shell",
                "render_slot",
                Payload::json(&json!({"slot": "center_stage"})).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        let surface: nacho_contracts::ui::UiSurface = host
            .kernel
            .call_service("service.ui.shell", "render_ui", Payload::empty())
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        (center_stage, surface)
    })
    .await
    .expect("the shell renders without Dyna views");
    assert_eq!(center_stage, json!({"nodes": []}));
    assert_eq!(surface.id, "nacho.ui.shell.window-root");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dyna-ui wasm build in DYNA_UI_WASM"]
async fn the_wasm_ui_in_the_plugins_dir_is_active_after_boot() {
    let wasm = std::env::var("DYNA_UI_WASM").expect("DYNA_UI_WASM");
    let dir = std::env::temp_dir().join(format!("dynacho-wasm-plugins-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(&wasm, dir.join("dyna_ui.wasm")).unwrap();
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory_with_plugins_dir(&plugins, &dir)
        .await
        .unwrap();
    let active: Vec<String> = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .filter(|p| p.state == PluginState::Active)
        .map(|p| p.id)
        .collect();
    assert!(active.iter().any(|id| id == "dyna.ui"), "{active:?}");
    let settings = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        host.kernel.call_service(
            "service.ui.shell",
            "render_slot",
            Payload::json(&json!({ "slot": "dyna_settings_main" })).unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let settings: Value = settings.parse_json().unwrap();
    let rendered = settings.to_string();
    assert!(rendered.contains("settings-tab-accounts"), "{settings}");
    for absent in [
        "settings-tab-models",
        "nacho.ui.conversation",
        "service.providers",
        "service.provider.opencode-go",
    ] {
        assert!(!rendered.contains(absent), "Settings exposes {absent}");
    }
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dyna-rooms-ui wasm build in DYNA_ROOMS_UI_WASM"]
async fn the_wasm_rooms_screens_in_the_plugins_dir_are_active_after_boot() {
    let wasm = std::env::var("DYNA_ROOMS_UI_WASM").expect("DYNA_ROOMS_UI_WASM");
    let dir = std::env::temp_dir().join(format!("dynacho-rooms-ui-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(&wasm, dir.join("dyna_rooms_ui.wasm")).unwrap();
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory_with_plugins_dir(&plugins, &dir)
        .await
        .unwrap();
    let active: Vec<String> = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .filter(|p| p.state == PluginState::Active)
        .map(|p| p.id)
        .collect();
    assert!(active.iter().any(|id| id == "dyna.rooms-ui"), "{active:?}");
    let slot = Payload::json(&json!({ "slot": "dyna_rooms_main" })).unwrap();
    let rendered = host
        .kernel
        .call_service("service.ui.shell", "render_slot", slot)
        .await
        .unwrap();
    let rendered: Value = rendered.parse_json().unwrap();
    let nodes = rendered["nodes"].as_array().map_or(0, Vec::len);
    assert_eq!(nodes, 1, "{rendered}");
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dyna-home wasm build in DYNA_HOME_WASM"]
async fn the_wasm_home_in_the_plugins_dir_is_active_after_boot() {
    let wasm = std::env::var("DYNA_HOME_WASM").expect("DYNA_HOME_WASM");
    let dir = std::env::temp_dir().join(format!("dynacho-home-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(&wasm, dir.join("dyna_home.wasm")).unwrap();
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory_with_plugins_dir(&plugins, &dir)
        .await
        .unwrap();
    let active: Vec<String> = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .filter(|p| p.state == PluginState::Active)
        .map(|p| p.id)
        .collect();
    assert!(active.iter().any(|id| id == "dyna.home"), "{active:?}");
    let slot = Payload::json(&json!({ "slot": "dyna_home_main" })).unwrap();
    let rendered = host
        .kernel
        .call_service("service.ui.shell", "render_slot", slot)
        .await
        .unwrap();
    let rendered: Value = rendered.parse_json().unwrap();
    let nodes = rendered["nodes"].as_array().map_or(0, Vec::len);
    assert_eq!(nodes, 1, "{rendered}");
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_registers_all_expected_runtimes() {
    let plugins = PluginsConfig::default();
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let listed = host
        .kernel
        .call_service("service.runtimes", "list", Payload::empty())
        .await
        .unwrap();
    let listed: Value = listed.parse_json().unwrap();
    let ids: BTreeSet<String> = listed["runtimes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|rt| rt["id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(ids, BTreeSet::from(["local".to_owned()]));
    let active_plugins: BTreeSet<String> = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .filter(|p| p.state == PluginState::Active)
        .map(|p| p.id)
        .collect();
    assert!(active_plugins.contains("nacho.compute.registry"));
    assert!(!active_plugins.contains("nacho.compute.local"));
    host.shutdown().await;
}

const ACTIVITY_SENTINEL: &str = "Job j-sentinel finished · exit 0 · 42s";

async fn append_activity_sentinel(kernel: &nacho_kernel::Kernel, session_id: &str) {
    let event: nacho_contracts::session::SessionEvent = kernel
        .call_service(
            nacho_contracts::services::SESSION,
            "append_event",
            Payload::json(&json!({
                "session_id": session_id, "kind": "activity", "payload": {"text": ACTIVITY_SENTINEL}
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(event.session_id, session_id);
    assert_eq!(event.kind, "activity");
    assert_eq!(event.payload["text"], ACTIVITY_SENTINEL);
}

mod agent_cli_mount;
mod allowed_tools;
mod codemode_claude_mounted;
mod codemode_pr1_mounted;
mod codemode_pr1_profiles;
mod codemode_pr2_mounted;
mod codemode_pr3_mounted;
mod codemode_tools_callback;
mod attachment_delivery;
mod compute_pr2_mounted;
mod connect_page;
mod details_panel_requests;
mod durable_context_events;
mod foreground_stop;
mod hydrate_archive;
mod launcher_routes;
mod machines_boundary;
mod marketplace;
mod office_preview;
mod ops_profile_tool;
mod optional_local_services;
mod profile_resolution;
mod wasm_sources;
