use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dyna_accounts_contracts::{ACCOUNT_SET_PREFERRED, ACCOUNTS_SERVICE, SESSION_BINDING};
use dyna_acp_providers::ClaudeVendor;
use dyna_jobs::{BoxedStreamTransport, DynaJobsNativePlugin, HostFrame};
use nacho_contracts::services;
use nacho_kernel::{Payload, PluginInstance};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::agent_cli_mount::upsert_account;
use super::codemode_pr1_mounted::ConfigurableCompute;
use super::codemode_pr2_mounted::{
    MultiRunTransport, PolicyAndToolsPlugin, assert_tool_res_err, assert_tool_res_ok, call_svc,
    collect_frames, create_acp_room, post_mcp, post_mcp_code_exec, probe_frames,
};
use crate::boot::DynachoHost;
use crate::config::{HostFileConfig, ResolvedConfig, ServeArgs};

const ROOMS: &str = "service.dyna_rooms";

const FAKE_CLAUDE_STREAM: &str = r#"#!/bin/sh
root="$(dirname "$0")"
is_session=0
for arg in "$@"; do
    if [ "$arg" = "--session-id" ] || [ "$arg" = "--resume" ]; then
        is_session=1
        break
    fi
done
if [ "$is_session" = "1" ]; then
    n=0
    if [ -f "$root/launch_count" ]; then n=$(cat "$root/launch_count"); fi
    n=$((n + 1))
    printf '%s\n' "$n" > "$root/launch_count"
    printf '%s\n' "$$" > "$root/launch-$n.pid"
    printf '%s\n' "${ENABLE_CLAUDEAI_MCP_SERVERS-__UNSET__}" > "$root/launch-$n.claudeai_mcp"
    : > "$root/launch-$n.args"
    for arg in "$@"; do
        printf '%s\n' "$arg" >> "$root/launch-$n.args"
    done
fi
while IFS= read -r line; do
    case "$line" in
        *'"subtype":"initialize"'*)
            req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
            ;;
        *'"subtype":"get_usage"'*)
            req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
            exit 0
            ;;
        *'"subtype":"set_model"'*)
            req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
            ;;
        *'"type":"user"'*)
            printf '{"type":"system","subtype":"init","claude_code_version":"2.1.0-fake","tools":["mcp__sandbox__code_exec"]}\n'
            printf '{"type":"result","subtype":"success","is_error":false,"result":"claude ok"}\n'
            ;;
        *)
            ;;
    esac
done
"#;

struct ClaudeFixture {
    host: DynachoHost,
    transport: Arc<MultiRunTransport>,
    policy: Arc<PolicyAndToolsPlugin>,
    managed_mcp_conflict: Arc<AtomicBool>,
    settles_rx: mpsc::UnboundedReceiver<Value>,
    mcp_shutdown: Option<oneshot::Sender<()>>,
}

async fn mount_claude_acp(
    host: &DynachoHost,
    dir: &Path,
    managed_mcp_conflict: Arc<AtomicBool>,
) -> oneshot::Sender<()> {
    let binary = dir.join("fake-claude");
    fs::write(&binary, FAKE_CLAUDE_STREAM).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let data_dir = dir.join("agent-cli");
    let flag = Arc::clone(&managed_mcp_conflict);
    let vendor: Arc<dyn dyna_acp_providers::AcpVendor> = Arc::new(
        ClaudeVendor::new(binary)
            .with_managed_mcp_check(Arc::new(move || flag.load(Ordering::SeqCst))),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind_addr = listener.local_addr().unwrap();
    let plugin = Arc::new(
        dyna_acp_providers::DynaAgentCliNativePlugin::new(
            data_dir.clone(),
            vec![vendor],
            Arc::new(agent_cli_host::AgentCliHost::new()),
            Ok(bind_addr),
        )
        .with_required_rooms_admission(),
    );
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let router = Arc::clone(&plugin).sandbox_mcp_router();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });
    host.kernel
        .register_plugin(
            plugin,
            Payload::json(&json!({ "data_dir": data_dir })).unwrap(),
        )
        .await
        .unwrap();
    shutdown_tx
}

async fn seed_claude_account_and_profiles(host: &DynachoHost, dir: &Path) {
    upsert_account(host, "claude-a", "claude-code").await;
    let cred_dir = dir.join("agent-cli/claude-code/accounts/claude-a");
    fs::create_dir_all(&cred_dir).unwrap();
    fs::write(cred_dir.join(".credentials.json"), "{}").unwrap();
    call_svc(
        host,
        ACCOUNTS_SERVICE,
        ACCOUNT_SET_PREFERRED,
        json!({ "account_id": "claude-a", "preferred": true }),
    )
    .await;
    for (name, narrow) in [("claude-ordinary", false), ("claude-narrow", true)] {
        call_svc(
            host,
            dyna_profiles::SERVICE,
            "create",
            json!({
                "profile": {
                    "name": name,
                    "provider": "claude-code",
                    "model": "claude-sonnet-4-6",
                    "codemode_only": narrow,
                }
            }),
        )
        .await;
    }
}

async fn setup_claude_host(dir: &Path) -> ClaudeFixture {
    let mut file = HostFileConfig::default();
    file.plugins.connect.no_tunnel = true;
    file.plugins.agent_cli.bind_addr = Some("127.0.0.1:0".to_owned());
    let args = ServeArgs {
        data_dir: Some(dir.to_path_buf()),
        ..ServeArgs::default()
    };
    let cfg = ResolvedConfig::resolve(&args, file, None).unwrap();
    let host = DynachoHost::boot(&cfg).await.unwrap();
    for id in [
        dyna_acp_providers::ID,
        dyna_jobs::manifest::ID,
        "nacho.runtime.cloudflare",
        "dyna.runtime-boat",
        "dyna.runtime-incus",
    ] {
        let _ = host.kernel.unload(id).await;
    }
    let managed_mcp_conflict = Arc::new(AtomicBool::new(false));
    let mcp_shutdown = mount_claude_acp(&host, dir, Arc::clone(&managed_mcp_conflict)).await;
    seed_claude_account_and_profiles(&host, dir).await;
    let transport = MultiRunTransport::new();
    let (settles_tx, settles_rx) = mpsc::unbounded_channel();
    let policy = PolicyAndToolsPlugin::new(settles_tx);
    for plugin in [
        Arc::new(ConfigurableCompute::new()) as Arc<dyn PluginInstance>,
        Arc::clone(&policy) as Arc<dyn PluginInstance>,
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(
            Arc::clone(&transport) as Arc<dyn BoxedStreamTransport>,
        )) as Arc<dyn PluginInstance>,
    ] {
        host.kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    ClaudeFixture {
        host,
        transport,
        policy,
        managed_mcp_conflict,
        settles_rx,
        mcp_shutdown: Some(mcp_shutdown),
    }
}

async fn post_and_settle(
    fixture: &mut ClaudeFixture,
    dir: &Path,
    room_id: &str,
    sid: &str,
    text: &str,
) -> Value {
    let posted = call_svc(
        &fixture.host,
        ROOMS,
        "owner_post",
        json!({ "room_id": room_id, "text": text }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = fixture
                .settles_rx
                .recv()
                .await
                .expect("settle channel closed");
            if ev["session_id"].as_str() == Some(sid) {
                return ev;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for settle; posted={posted}; launches={}",
            launch_count(dir)
        )
    })
}

fn launch_count(dir: &Path) -> usize {
    fs::read_to_string(dir.join("launch_count"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn launch_args(dir: &Path, n: usize) -> Vec<String> {
    fs::read_to_string(dir.join(format!("launch-{n}.args")))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn launch_pid(dir: &Path, n: usize) -> String {
    fs::read_to_string(dir.join(format!("launch-{n}.pid")))
        .unwrap()
        .trim()
        .to_owned()
}

fn launch_claudeai_mcp_env(dir: &Path, n: usize) -> String {
    fs::read_to_string(dir.join(format!("launch-{n}.claudeai_mcp")))
        .unwrap()
        .trim()
        .to_owned()
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

fn read_mcp_creds(mcp_path: &Path) -> (String, String) {
    let raw: Value = serde_json::from_slice(&fs::read(mcp_path).unwrap()).unwrap();
    let sandbox = &raw["mcpServers"]["sandbox"];
    (
        sandbox["url"].as_str().unwrap().to_owned(),
        sandbox["headers"]["Authorization"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

async fn session_binding(host: &DynachoHost, sid: &str) -> Value {
    call_svc(
        host,
        dyna_acp_providers::SERVICE,
        SESSION_BINDING,
        json!({ "session_id": sid }),
    )
    .await
}

async fn session_checkpoint(host: &DynachoHost, sid: &str) -> Value {
    call_svc(
        host,
        services::SESSION,
        "get_checkpoint",
        json!({ "session_id": sid }),
    )
    .await
}

fn assert_pid_alive(pid: &str) {
    let alive = std::process::Command::new("kill")
        .args(["-0", pid])
        .status()
        .unwrap();
    assert!(alive.success(), "live claude process {pid} was killed");
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_to_narrow_managed_mcp_conflict_preserves_session_and_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_claude_host(dir.path()).await;
    let (room_id, sid) = create_acp_room(&fixture.host, "claude-conflict", "claude-ordinary").await;

    let settle_1 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "ordinary turn 1").await;
    assert_eq!(settle_1["outcome"], "completed", "{settle_1}");
    assert_eq!(launch_count(dir.path()), 1);

    let pid_before = launch_pid(dir.path(), 1);
    let native_id_before = session_binding(&fixture.host, &sid).await["owner"]["native_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let cp_before = session_checkpoint(&fixture.host, &sid).await;
    assert!(cp_before["checkpoint"].is_object(), "{cp_before}");

    fixture.managed_mcp_conflict.store(true, Ordering::SeqCst);
    call_svc(
        &fixture.host,
        ROOMS,
        "owner_set_profile",
        json!({ "room_id": room_id, "session_id": sid, "profile": "claude-narrow" }),
    )
    .await;

    let settle_2 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "narrow blocked").await;
    assert_eq!(settle_2["outcome"], "failed", "{settle_2}");
    assert!(
        settle_2["error"].as_str().is_some_and(|e| e.contains("managed-mcp.json")),
        "{settle_2}"
    );
    assert_eq!(launch_count(dir.path()), 1);

    let binding_after = session_binding(&fixture.host, &sid).await;
    assert_eq!(binding_after["owner"]["native_session_id"], native_id_before);
    assert!(binding_after["abandoned_native"].is_null(), "{binding_after}");
    let cp_after = session_checkpoint(&fixture.host, &sid).await;
    assert_eq!(cp_after["checkpoint"], cp_before["checkpoint"]);
    assert_pid_alive(&pid_before);

    call_svc(
        &fixture.host,
        ROOMS,
        "owner_set_profile",
        json!({ "room_id": room_id, "session_id": sid, "profile": "claude-ordinary" }),
    )
    .await;
    let settle_3 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "ordinary still usable").await;
    assert_eq!(settle_3["outcome"], "completed", "{settle_3}");
    assert_eq!(launch_count(dir.path()), 1);
    assert_eq!(session_binding(&fixture.host, &sid).await["owner"]["native_session_id"], native_id_before);
    assert_pid_alive(&pid_before);

    drop(fixture.mcp_shutdown.take());
    fixture.host.shutdown().await;
}

async fn assert_narrow_mcp_and_boxed_exclusions(
    transport: &MultiRunTransport,
    url: &str,
    auth: &str,
) {
    let list_res = post_mcp(url, auth, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let tools = list_res["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, vec!["code_exec"]);
    let desc = tools[0]["description"].as_str().unwrap();
    assert!(desc.contains("allowed_tool"), "missing enriched tool in {desc}");
    assert!(!desc.contains("exact_secret"), "leaked excluded tool in {desc}");

    let rejected = post_mcp(
        url,
        auth,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "allowed_tool", "arguments": {} } }),
    )
    .await;
    assert!(
        rejected["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("is not declared for this CLI session")),
        "expected tool_not_declared refusal: {rejected}"
    );

    let mut rx = transport.enqueue(probe_frames());
    let reply = post_mcp_code_exec(url, auth).await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let frames = collect_frames(&mut rx).await;
    let HostFrame::ToolRes { result: Some(list_val), .. } = &frames[0] else {
        panic!("expected tools/list ToolRes");
    };
    let boxed: Vec<&str> = list_val["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(boxed.contains(&"allowed_tool"));
    for blocked in ["exact_secret", "foo_alpha", "foo_beta", "code_exec", "run_command"] {
        assert!(!boxed.contains(&blocked), "{blocked} leaked in {boxed:?}");
    }
    assert_tool_res_ok(&frames, "allowed", "ok:allowed_tool");
    assert_tool_res_err(&frames, "exact", "tool_excluded");
    assert_tool_res_err(&frames, "prefix", "tool_excluded");
    assert_tool_res_err(&frames, "recursive", "tool_excluded");
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_narrow_admission_mcp_exclusions_and_missing_compute_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_claude_host(dir.path()).await;
    let (room_id, sid) = create_acp_room(&fixture.host, "claude-narrow-room", "claude-narrow").await;
    fixture.policy.exclusions_by_session.lock().unwrap().insert(
        sid.clone(),
        vec!["exact_secret".to_owned(), "foo_*".to_owned()],
    );

    let settle_1 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "narrow turn 1").await;
    assert_eq!(settle_1["outcome"], "completed", "{settle_1}");
    assert_eq!(launch_count(dir.path()), 1);

    let args_1 = launch_args(dir.path(), 1);
    assert!(args_1.iter().any(|a| a == "--strict-mcp-config"));
    assert!(!args_1.iter().any(|a| a == "--allowedTools"));
    assert_eq!(launch_claudeai_mcp_env(dir.path(), 1), "false");

    let expected_mcp_path = dir.path().join("agent-cli/sessions").join(&sid).join("mcp.json");
    let spawned_mcp_path = Path::new(arg_value(&args_1, "--mcp-config").expect("missing --mcp-config"));
    assert_eq!(spawned_mcp_path, expected_mcp_path);
    let (url, auth) = read_mcp_creds(spawned_mcp_path);
    assert_narrow_mcp_and_boxed_exclusions(&fixture.transport, &url, &auth).await;

    let cp_before = session_checkpoint(&fixture.host, &sid).await;
    fixture.host.kernel.unload("test.pr1-compute").await.unwrap();
    call_svc(&fixture.host, services::COMPUTE, "unregister", json!({ "id": "pr1-box" })).await;

    let settle_2 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "missing compute").await;
    assert_eq!(settle_2["outcome"], "failed", "{settle_2}");
    assert!(
        settle_2["error"]
            .as_str()
            .is_some_and(|e| e.contains("no working boxed tool bridge")),
        "expected narrow_acp_unavailable refusal: {settle_2}"
    );
    assert_eq!(launch_count(dir.path()), 1);
    let cp_after = session_checkpoint(&fixture.host, &sid).await;
    assert_eq!(cp_after["checkpoint"], cp_before["checkpoint"]);

    drop(fixture.mcp_shutdown.take());
    fixture.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_mode_flips_reopen_fresh_while_ordinary_remount_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_claude_host(dir.path()).await;
    let (room_id, sid) = create_acp_room(&fixture.host, "claude-flips", "claude-ordinary").await;

    let s1 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "ordinary 1").await;
    assert_eq!(s1["outcome"], "completed", "{s1}");
    assert_eq!(launch_count(dir.path()), 1);
    let args_1 = launch_args(dir.path(), 1);
    let sid_1 = arg_value(&args_1, "--session-id").unwrap().to_owned();
    assert!(arg_value(&args_1, "--resume").is_none());

    drop(fixture.mcp_shutdown.take());
    fixture.host.kernel.unload(dyna_acp_providers::ID).await.unwrap();
    fixture.mcp_shutdown = Some(
        mount_claude_acp(&fixture.host, dir.path(), Arc::clone(&fixture.managed_mcp_conflict))
            .await,
    );

    let s2 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "ordinary remount resume").await;
    assert_eq!(s2["outcome"], "completed", "{s2}");
    assert_eq!(launch_count(dir.path()), 2);
    let args_2 = launch_args(dir.path(), 2);
    assert_eq!(arg_value(&args_2, "--resume"), Some(sid_1.as_str()));
    assert!(arg_value(&args_2, "--session-id").is_none());

    call_svc(
        &fixture.host,
        ROOMS,
        "owner_set_profile",
        json!({ "room_id": room_id, "session_id": sid, "profile": "claude-narrow" }),
    )
    .await;
    let s3 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "flip off to on").await;
    assert_eq!(s3["outcome"], "completed", "{s3}");
    assert_eq!(launch_count(dir.path()), 3);
    let args_3 = launch_args(dir.path(), 3);
    let sid_2 = arg_value(&args_3, "--session-id").unwrap().to_owned();
    assert_ne!(sid_2, sid_1);
    assert!(arg_value(&args_3, "--resume").is_none());

    call_svc(
        &fixture.host,
        ROOMS,
        "owner_set_profile",
        json!({ "room_id": room_id, "session_id": sid, "profile": "claude-ordinary" }),
    )
    .await;
    let s4 = post_and_settle(&mut fixture, dir.path(), &room_id, &sid, "flip on to off").await;
    assert_eq!(s4["outcome"], "completed", "{s4}");
    assert_eq!(launch_count(dir.path()), 4);
    let args_4 = launch_args(dir.path(), 4);
    let sid_3 = arg_value(&args_4, "--session-id").unwrap().to_owned();
    assert_ne!(sid_3, sid_2);
    assert_ne!(sid_3, sid_1);
    assert!(arg_value(&args_4, "--resume").is_none());

    drop(fixture.mcp_shutdown.take());
    fixture.host.shutdown().await;
}
