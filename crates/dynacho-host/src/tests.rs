#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use nacho_kernel::{Payload, PluginState};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::boot::DynachoHost;
use crate::config::{
    ConfigError, HostFileConfig, PluginsConfig, ResolvedConfig, ServeArgs, validate_bind_security,
};
use crate::http::{ServeError, build_router, serve_with_shutdown};

const EXPECTED_DYNA_AND_COMPUTE_PLUGINS: &[&str] = &[
    "dyna.compute-hosts",
    "dyna.compute-host-ssh",
    "dyna.model-pool",
    "dyna.responsibilities",
    "dyna.link",
    "dyna.sharedfs",
    "dyna.runtime-podman",
    "dyna.images",
    "dyna.ci",
    "dyna.rooms",
    "dyna.ops",
    "dyna.github",
    "dyna.subscriptions",
    "dyna.workflows",
    "dyna.goals",
    "dyna.checkins",
    "dyna.agents-md",
    "dyna.context",
    "dyna.prompt-diff",
    "dyna.owner",
    "dyna.ui",
];

fn sample_full_toml() -> &'static str {
    r#"
[host]
bind = "127.0.0.1:7421"
data_dir = "/tmp/dynacho-test"

[plugins.link]
bind_addr = "127.0.0.1:0"

[plugins.rooms.model_config]
provider = "configured-provider"
model = "configured-model"

[plugins.checkins]
stall_ms = 600000
checkin_interval_ms = 1800000
escalate_ms = 3600000
tick_interval_ms = 60000

[plugins.context]
owner_utc_offset_minutes = -360
time_bucket_minutes = 5
max_depth = 3

[plugins.agents_md]
extra_paths = ["/etc/dynacho/AGENTS.md"]
max_bytes_per_file = 16384

[plugins.sharedfs]
local_binary = "dynacho-sharefs"
remote_binary = "dynacho-sharefs"
server_root = "/tmp/dynacho-test/sharedfs"
server_socket = "/tmp/dynacho-test-share.sock"
remote_mount_dir = "/tmp/dynacho-sharefs/mount"
remote_cache_dir = "/tmp/dynacho-sharefs/cache"
remote_socket = "/tmp/dynacho-sharefs/server.sock"

[plugins.runtime_podman]
image = "nacho-box:latest"
host_id = "arch"
cpu_milli = 2000
memory_mb = 4096
pids_limit = 512

[plugins.ci]
scaleset_helper = "dyna-ci-scaleset"

[plugins.model_pool]
db_path = "/tmp/dynacho-test/custom-pool.sqlite"
"#
}

#[test]
fn empty_toml_has_no_hardcoded_provider_or_model() {
    let cfg = HostFileConfig::from_toml_str("").unwrap();
    assert!(cfg.plugins.rooms.model_config.is_none());
    assert!(cfg.plugins.runtime_podman.is_none());
    assert!(cfg.host.bind.is_none());
    assert!(cfg.host.data_dir.is_none());
}

#[test]
fn full_toml_parses_all_plugin_sections() {
    let cfg = HostFileConfig::from_toml_str(sample_full_toml()).unwrap();
    assert_eq!(cfg.host.bind.as_deref(), Some("127.0.0.1:7421"));
    assert_eq!(
        cfg.plugins.link.bind_addr.as_deref(),
        Some("127.0.0.1:0")
    );
    let model = cfg.plugins.rooms.model_config.as_ref().unwrap();
    assert_eq!(model.provider, "configured-provider");
    assert_eq!(model.model, "configured-model");
    assert_eq!(cfg.plugins.checkins.stall_ms, 600_000);
    assert_eq!(cfg.plugins.context.owner_utc_offset_minutes, -360);
    assert_eq!(cfg.plugins.context.time_bucket_minutes, 5);
    assert_eq!(cfg.plugins.context.max_depth, 3);
    assert_eq!(cfg.plugins.agents_md.max_bytes_per_file, 16_384);
    assert_eq!(
        cfg.plugins.sharedfs.server_root,
        "/tmp/dynacho-test/sharedfs"
    );
    let podman = cfg.plugins.runtime_podman.as_ref().unwrap();
    assert_eq!(podman.image, "nacho-box:latest");
    assert_eq!(podman.host_id.as_deref(), Some("arch"));
    assert_eq!(cfg.plugins.ci.scaleset_helper, "dyna-ci-scaleset");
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
fn rejects_empty_provider_or_model_in_toml() {
    let missing_provider = r#"
[plugins.rooms.model_config]
provider = "   "
model = "some-model"
"#;
    assert!(matches!(
        HostFileConfig::from_toml_str(missing_provider),
        Err(ConfigError::InvalidModelConfig)
    ));

    let missing_model = r#"
[plugins.rooms.model_config]
provider = "some-provider"
model = ""
"#;
    assert!(matches!(
        HostFileConfig::from_toml_str(missing_model),
        Err(ConfigError::InvalidModelConfig)
    ));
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
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());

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
    for expected in EXPECTED_DYNA_AND_COMPUTE_PLUGINS {
        assert!(
            active_ids.contains(expected),
            "missing expected active plugin: {expected}"
        );
    }
    assert!(
        status.plugins.len() >= 38 + EXPECTED_DYNA_AND_COMPUTE_PLUGINS.len(),
        "expected >= 53 active plugins, got {}",
        status.plugins.len()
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
async fn sessions_get_rooms_session_tool_and_no_nacho_thread_or_swarm_tools() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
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
    ] {
        assert!(!names.contains(gone), "{gone} is still offered");
    }
    let ids: BTreeSet<String> = host.kernel.status().plugins.into_iter().map(|p| p.id).collect();
    assert!(!ids.contains("nacho.orchestration") && !ids.contains("nacho.swarm"));
    host.shutdown().await;
}

#[tokio::test]
async fn serve_refuses_non_loopback_without_token() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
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
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));

    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/owner/service/service.dyna_model_pool/list_accounts")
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
                .uri("/owner/service/service.dyna_model_pool/list_accounts")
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
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));

    let accounts_resp = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_model_pool",
        "list_accounts",
        json!({}),
    )
    .await;
    assert_eq!(accounts_resp.0, StatusCode::OK);
    assert_eq!(accounts_resp.1, json!([]));

    let create_resp = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_rooms",
        "create_room",
        json!({
            "name": "e2e-smoke",
            "root_name": "root",
            "root_profile": "default",
            "root_host": "local"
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
fn api_key_env_resolves_from_environment_and_rejects_inline_or_missing() {
    let inline = r#"
[plugins.rooms.model_config]
provider = "openai"
model = "test-model"
base_url = "https://example.invalid/v1"
api_key = "sk-inline-secret"
"#;
    assert!(matches!(
        HostFileConfig::from_toml_str(inline),
        Err(ConfigError::InlineApiKeyNotAllowed)
    ));

    let empty_env = r#"
[plugins.rooms.model_config]
provider = "openai"
model = "test-model"
api_key_env = "   "
"#;
    assert!(matches!(
        HostFileConfig::from_toml_str(empty_env),
        Err(ConfigError::InvalidApiKeyEnv)
    ));

    let valid = r#"
[plugins.rooms.model_config]
provider = "openai"
model = "test-model"
base_url = "https://example.invalid/v1"
api_key_env = "E2E_PROVIDER_KEY"
"#;
    let file = HostFileConfig::from_toml_str(valid).unwrap();
    let missing = ResolvedConfig::resolve_with_env(&ServeArgs::default(), file.clone(), None, |_| {
        None
    });
    assert!(matches!(
        missing,
        Err(ConfigError::MissingApiKeyEnv(ref name)) if name == "E2E_PROVIDER_KEY"
    ));

    let resolved = ResolvedConfig::resolve_with_env(&ServeArgs::default(), file, None, |name| {
        (name == "E2E_PROVIDER_KEY").then(|| "sk-from-env".to_owned())
    })
    .unwrap();
    let mount_cfg = resolved.plugins.rooms.to_mount_payload().model_config.unwrap();
    assert_eq!(mount_cfg.provider, "openai");
    assert_eq!(mount_cfg.model, "test-model");
    assert_eq!(
        mount_cfg.base_url.as_deref(),
        Some("https://example.invalid/v1")
    );
    assert_eq!(mount_cfg.api_key.as_deref(), Some("sk-from-env"));
}

const PLANNED_UNMOUNTED_CALLERS: &[(&str, &str)] = &[
    ("nacho.host", "proposed reserved host caller ID in issue-host-caller.md"),
    ("dyna.ui.accounts", "accounts UI plugin waiting on Nacho Settings sections (#23)"),
];

#[tokio::test]
async fn all_allowlisted_caller_ids_are_mounted_or_explicitly_planned() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());

    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let mounted_ids: BTreeSet<String> = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .map(|p| p.id)
        .collect();

    let planned: BTreeSet<&str> = PLANNED_UNMOUNTED_CALLERS
        .iter()
        .map(|(id, reason)| {
            assert!(!reason.trim().is_empty(), "planned caller {id} needs a reason");
            assert!(
                !mounted_ids.contains(*id),
                "planned caller {id} is now mounted; remove it from PLANNED_UNMOUNTED_CALLERS"
            );
            *id
        })
        .collect();

    let policies: Vec<(&str, dyna_caller::CallerPolicy)> = vec![
        ("dyna.checkins", dyna_checkins_plugin::caller_policy()),
        ("dyna.ci", dyna_ci_plugin::caller_policy()),
        ("dyna.compute-host-ssh", dyna_compute_host_ssh::caller_policy()),
        ("dyna.compute-hosts", dyna_compute_hosts::caller_policy()),
        ("dyna.context", dyna_context_plugin::caller_policy()),
        ("dyna.github", dyna_github_plugin::caller_policy()),
        ("dyna.goals", dyna_goals_plugin::caller_policy()),
        ("dyna.images", dyna_images_plugin::caller_policy()),
        ("dyna.link", dyna_link_plugin::caller_policy()),
        ("dyna.model-pool", dyna_model_pool::caller_policy()),
        ("dyna.prompt-diff", dyna_prompt_diff_plugin::caller_policy()),
        ("dyna.ops", dyna_ops_plugin::caller_policy()),
        ("dyna.responsibilities", dyna_responsibilities_plugin::caller_policy()),
        ("dyna.rooms", dyna_rooms_plugin::caller_policy()),
        ("dyna.sharedfs", dyna_sharedfs::caller_policy()),
        ("dyna.subscriptions", dyna_subscriptions_plugin::caller_policy()),
        ("dyna.ui", dyna_ui_plugin::caller_policy()),
        ("dyna.workflows", dyna_workflows_plugin::caller_policy()),
    ];

    let mut unknown = Vec::new();
    for (plugin_id, policy) in &policies {
        for caller in policy.caller_ids() {
            if !mounted_ids.contains(caller) && !planned.contains(caller) {
                unknown.push(format!("{plugin_id} allowlists unknown caller '{caller}'"));
            }
        }
    }

    host.shutdown().await;
    assert!(
        unknown.is_empty(),
        "allowlisted caller IDs not mounted or in PLANNED_UNMOUNTED_CALLERS:\n{}",
        unknown.join("\n")
    );
}
