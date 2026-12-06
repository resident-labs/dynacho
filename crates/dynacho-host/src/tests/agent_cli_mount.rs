use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountState, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes,
    UPSERT_ACCOUNT, UpsertAccountReq,
};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::{services, topics};
use nacho_kernel::Payload;

use super::*;

mod account_switch;
mod pinned;
mod recovery;
mod restriction;

async fn seed_legacy_direct_acp_runtime(config: &ResolvedConfig) {
    let host = DynachoHost::boot(config).await.unwrap();
    let legacy_target = json!({
        "id": dyna_acp_providers::RUNTIME_ID,
        "plugin_id": dyna_acp_providers::ID,
        "service": dyna_acp_providers::SERVICE,
        "label": "Agent CLI",
        "icon": "terminal",
        "description": "Legacy direct ACP runtime",
        "readiness": "ready"
    });
    host.kernel
        .call_service(
            services::RUNTIMES,
            "register",
            Payload::json(&json!({ "target": legacy_target })).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !has_direct_acp_runtime(&host).await,
        "runtime-registry allowlist must refuse direct ACP runtime registration"
    );
    let mut targets: Value = host
        .kernel
        .call_service(
            services::STORAGE,
            "kv_get",
            Payload::json(&KvGetReq {
                namespace: "runtimes".to_owned(),
                key: "targets".to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json::<KvGetRes>()
        .unwrap()
        .value
        .unwrap_or_else(|| json!({}));
    targets[dyna_acp_providers::RUNTIME_ID] = legacy_target;
    host.kernel
        .call_service(
            services::STORAGE,
            "kv_put",
            Payload::json(&KvPutReq {
                namespace: "runtimes".to_owned(),
                key: "targets".to_owned(),
                value: targets,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_removes_legacy_agent_cli_runtime_and_routes_acp_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(dir.path().to_path_buf()),
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();
    seed_legacy_direct_acp_runtime(&config).await;
    let host = DynachoHost::boot(&config).await.unwrap();
    assert!(
        !has_direct_acp_runtime(&host).await,
        "boot must remove the persisted direct ACP runtime target"
    );

    let providers: ListAccountProvidersRes = host
        .kernel
        .call_service(
            ACCOUNTS_SERVICE,
            LIST_ACCOUNT_PROVIDERS,
            Payload::empty(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    for id in ["antigravity", "mistral-vibe", "claude-code"] {
        let provider = providers
            .providers
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing account provider {id}"));
        assert_eq!(
            provider.runtime_id.as_deref(),
            Some(dyna_acp_providers::RUNTIME_ID)
        );
        upsert_account(&host, &format!("{id}-fixture"), id).await;
        assert_eq!(
            pre_turn_service(&host, id).await.as_deref(),
            Some(dyna_acp_providers::SERVICE)
        );
    }
    assert_eq!(pre_turn_service(&host, "mock").await, None);

    host.shutdown().await;
}

async fn has_direct_acp_runtime(host: &DynachoHost) -> bool {
    let runtimes: ListRuntimesRes = host
        .kernel
        .call_service(services::RUNTIMES, "list", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    runtimes
        .runtimes
        .iter()
        .any(|target| target.id == dyna_acp_providers::RUNTIME_ID)
}

async fn pre_turn_service(host: &DynachoHost, provider: &str) -> Option<String> {
    let pre = PreTurnPayload {
        session_id: format!("ses_{provider}"),
        turn_id: 1,
        model_config: ModelConfig {
            provider: provider.to_owned(),
            model: "default".to_owned(),
            account_id: None,
            api_key: None,
            base_url: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        external_loop_service: None,
        abort_reason: None,
    };
    let resolved: PreTurnPayload = host
        .kernel
        .emit(topics::AGENT_PRE_TURN, Payload::json(&pre).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    resolved.external_loop_service
}

#[tokio::test]
async fn pre_turn_chain_resolves_profiles_and_acp_accounts_via_provider_pool() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    for (id, provider_id) in [("o1", "openai"), ("a1", "antigravity")] {
        upsert_account(&host, id, provider_id).await;
    }
    host.kernel
        .call_service(
            dyna_profiles::SERVICE,
            "create",
            Payload::json(&json!({
                "profile": {
                    "name": "sol",
                    "provider": "openai",
                    "model": "gpt-5.3-codex"
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

    let prof = emit_pre_turn(&host, dyna_profiles::SERVICE, "sol").await;
    assert_eq!(prof.model_config.provider, dyna_profiles::SERVICE);
    assert_eq!(prof.model_config.model, "sol");
    assert_eq!(prof.model_config.account_id.as_deref(), Some("o1"));
    assert_eq!(prof.external_loop_service, None);

    let acp = emit_pre_turn(&host, "antigravity", "gemini-3-pro").await;
    assert_eq!(acp.model_config.account_id.as_deref(), Some("a1"));
    assert_eq!(
        acp.external_loop_service.as_deref(),
        Some(dyna_acp_providers::SERVICE)
    );

    host.shutdown().await;
}

pub(super) async fn upsert_account(host: &DynachoHost, id: &str, provider_id: &str) {
    let req = UpsertAccountReq {
        id: id.to_owned(),
        provider_id: provider_id.to_owned(),
        label: id.to_owned(),
        identity: format!("{id}@test"),
        state: AccountState::Active,
        reason: None,
    };
    host.kernel
        .call_service(ACCOUNTS_SERVICE, UPSERT_ACCOUNT, Payload::json(&req).unwrap())
        .await
        .unwrap();
}

async fn emit_pre_turn(host: &DynachoHost, provider: &str, model: &str) -> PreTurnPayload {
    let pre = PreTurnPayload {
        session_id: format!("ses_{provider}_{model}"),
        turn_id: 1,
        model_config: ModelConfig {
            provider: provider.to_owned(),
            model: model.to_owned(),
            account_id: None,
            api_key: None,
            base_url: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        external_loop_service: None,
        abort_reason: None,
    };
    host.kernel
        .emit(topics::AGENT_PRE_TURN, Payload::json(&pre).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn boot_with_fake_cli(dir: &Path, cli: &str) -> DynachoHost {
    boot_with_fake_clis(dir, cli, None).await
}

async fn boot_with_fake_clis(dir: &Path, cli: &str, claude: Option<&str>) -> DynachoHost {
    let binary = dir.join("fake-acp");
    fs::write(&binary, cli).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let mut file = HostFileConfig::default();
    file.plugins.connect.no_tunnel = true;
    file.plugins.agent_cli.agy_binary = Some(binary.clone());
    file.plugins.agent_cli.vibe_binary = Some(binary);
    if let Some(script) = claude {
        let binary = dir.join("fake-claude");
        fs::write(&binary, script).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        file.plugins.agent_cli.claude_binary = Some(binary);
    }
    file.plugins.agent_cli.bind_addr = Some("127.0.0.1:0".to_owned());
    let args = ServeArgs {
        data_dir: Some(dir.to_path_buf()),
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, file, None).unwrap();
    DynachoHost::boot(&config).await.unwrap()
}

const SANDBOX_MCP_PING_CLI: &str = r#"#!/bin/sh
root=${0%/*}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$root/acp-wire.jsonl"
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) result='{"protocolVersion":1}' ;;
        *'"method":"session/new"'*) result='{"sessionId":"s_mcp"}' ;;
        *'"method":"session/set_config_option"'*) result='{}' ;;
        *'"method":"session/prompt"'*)
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s_mcp","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}\n'
            result='{"stopReason":"end_turn"}' ;;
        *) continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

#[tokio::test(flavor = "multi_thread")]
async fn host_owned_sandbox_mcp_listener_serves_without_git_bind() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_cli(dir.path(), SANDBOX_MCP_PING_CLI).await;
    assert!(host.git_bind.is_none());
    upsert_account(&host, "agy-mcp-fixture", "antigravity").await;

    let turn_req = json!({
        "session_id": "ses_mcp_host",
        "turn_id": 1,
        "prompt": "hello",
        "images": [],
        "system_prompt": null,
        "model_config": { "provider": "antigravity", "model": "gemini-3-pro", "account_id": "agy-mcp-fixture" },
    });
    host.kernel
        .call_service(
            dyna_acp_providers::SERVICE,
            "run_external_turn",
            Payload::json(&turn_req).unwrap(),
        )
        .await
        .unwrap();

    let frames = wire_requests(dir.path());
    let new_session = frames
        .iter()
        .find(|f| f["method"] == "session/new")
        .expect("missing session/new wire frame");
    let server = &new_session["params"]["mcpServers"][0];
    let url = server["url"].as_str().unwrap();
    let auth = server["headers"][0]["value"].as_str().unwrap();
    let rest = url.strip_prefix("http://").expect("expected http URL");
    let (host_port, path) = rest.split_once('/').expect("expected URL path");
    let addr: std::net::SocketAddr = host_port.parse().expect("expected SocketAddr host:port");
    assert!(addr.ip().is_loopback());
    assert_eq!(path, "mcp/ses_mcp_host/sandbox");

    let client = wreq::Client::new();
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string();
    let unauth = client
        .post(url)
        .header("content-type", "application/json")
        .body(ping.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);
    let authed = client
        .post(url)
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(ping)
        .send()
        .await
        .unwrap();
    assert_eq!(authed.status().as_u16(), 200);
    let body: Value = serde_json::from_str(&authed.text().await.unwrap()).unwrap();
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"], json!({}));
    assert!(body.get("error").is_none());
    host.shutdown().await;
}

fn wire_requests(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join("acp-wire.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
