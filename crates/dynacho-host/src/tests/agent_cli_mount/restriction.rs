use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dyna_accounts_contracts::{LIST_ACCOUNTS, ListAccountsRes, TOPIC_ACCOUNT_SWITCH};
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, PluginInstance};
use serde_json::Value;

use super::*;

const SESSION: &str = "ses_acp_restriction";
const PROVIDER: &str = "antigravity";
const ACCOUNT: &str = "restriction-original";
const ALTERNATIVE: &str = "restriction-alternative";
const NATIVE: &str = "existing-native-conversation";
const MODEL: &str = "gemini-3-pro";

const CLI: &str = r#"#!/bin/sh
while IFS= read -r line; do
    printf '%s\n' "$line" >> "${0%/*}/acp-wire.jsonl"
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id" ;;
        *'"method":"session/resume"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":403,"message":"Fixture HTTP 403 restricted"}}\n' "$id" ;;
        *'"method":"session/new"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"fresh-native-conversation"}}\n' "$id" ;;
        *'"method":"session/set_config_option"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
        *'"method":"session/prompt"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Unexpected fixture method"}}\n' "$id" ;;
    esac
done
"#;

#[derive(Default)]
struct SwitchEvents(AtomicUsize);

impl PluginInstance for SwitchEvents {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.acp-restriction-switch-listener".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.subscribe(TOPIC_ACCOUNT_SWITCH)?;
            Ok(())
        })
    }

    fn on_event<'a>(&'a self, _: &'a str, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    }
}

#[tokio::test]
async fn resume_restriction_quarantines_without_prompting_or_switching() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_fixture(dir.path()).await;
    let switches = Arc::new(SwitchEvents::default());
    host.kernel
        .register_plugin(switches.clone(), Payload::empty())
        .await
        .unwrap();
    for account in [ACCOUNT, ALTERNATIVE] {
        upsert_account(&host, account, PROVIDER).await;
    }
    seed_conversation(&host).await;

    let result = run_fixture_turn(&host, PROVIDER, MODEL).await;
    assert_eq!(result.turn_id, 2);
    assert!(
        matches!(result.phase, LoopPhase::Failed { error } if error.contains("Fixture HTTP 403 restricted"))
    );
    assert_wire_stopped_at_resume(dir.path());
    assert_quarantined(&host).await;
    assert_eq!(switches.0.load(Ordering::Relaxed), 0);
    host.shutdown().await;
}

#[tokio::test]
async fn local_spawn_permission_error_leaves_the_account_eligible() {
    const VIBE: &str = "mistral-vibe";
    const VIBE_MODEL: &str = "devstral-2";

    let dir = tempfile::tempdir().unwrap();
    let host = boot_fixture(dir.path()).await;
    let binary = dir.path().join("fake-acp");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o600)).unwrap();
    upsert_account(&host, ACCOUNT, VIBE).await;
    host.kernel
        .call_service(
            services::SESSION,
            "create_session",
            Payload::json(&json!({"id": SESSION})).unwrap(),
        )
        .await
        .unwrap();

    let refused = run_fixture_turn(&host, VIBE, VIBE_MODEL).await;
    assert!(
        matches!(refused.phase, LoopPhase::Failed { error } if error.contains("Permission denied"))
    );
    assert!(!dir.path().join("acp-wire.jsonl").exists());
    let accounts = list_accounts(&host, VIBE).await;
    assert_eq!(accounts.accounts[0].id, ACCOUNT);
    assert_eq!(accounts.accounts[0].state, AccountState::Active);

    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let next = run_fixture_turn(&host, VIBE, VIBE_MODEL).await;
    assert_eq!(next.turn_id, 2);
    assert!(matches!(next.phase, LoopPhase::Completed { .. }));
    let requests = wire_requests(dir.path());
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"] == "session/prompt")
            .count(),
        1
    );
    host.shutdown().await;
}

async fn run_fixture_turn(host: &DynachoHost, provider: &str, model: &str) -> TurnRes {
    let turn = host.kernel.call_service(
        services::LOOP,
        "run_turn",
        Payload::json(&json!({
            "session_id": SESSION,
            "prompt": "Continue the conversation",
            "model_config": {"provider": provider, "account_id": ACCOUNT, "model": model},
        }))
        .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(15), turn)
        .await
        .unwrap()
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn boot_fixture(dir: &Path) -> DynachoHost {
    let binary = dir.join("fake-acp");
    fs::write(&binary, CLI).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let mut file = HostFileConfig::default();
    file.plugins.connect.no_tunnel = true;
    file.plugins.agent_cli.agy_binary = Some(binary.clone());
    file.plugins.agent_cli.vibe_binary = Some(binary);
    file.plugins.agent_cli.bind_addr = Some("127.0.0.1:0".to_owned());
    let args = ServeArgs {
        data_dir: Some(dir.to_path_buf()),
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, file, None).unwrap();
    DynachoHost::boot(&config).await.unwrap()
}

async fn seed_conversation(host: &DynachoHost) {
    for (service, method, body) in [
        (services::SESSION, "create_session", json!({"id": SESSION})),
        (
            services::SESSION,
            "save_checkpoint",
            json!({"session_id": SESSION, "checkpoint": {
                "session_id": SESSION, "turn_id": 1, "step": 0, "max_steps": 10,
                "phase": {"phase": "idle"}, "messages": [],
                "model_config": {"provider": PROVIDER, "account_id": ACCOUNT, "model": MODEL}
            }}),
        ),
        (
            services::STORAGE,
            "kv_put",
            json!({
                "namespace": "dyna_agent_cli", "key": format!("acp_sid:{SESSION}"),
                "value": {"provider_id": PROVIDER, "account_id": ACCOUNT, "acp_session_id": NATIVE}
            }),
        ),
    ] {
        host.kernel
            .call_service(service, method, Payload::json(&body).unwrap())
            .await
            .unwrap();
    }
}

fn assert_wire_stopped_at_resume(dir: &Path) {
    let requests = wire_requests(dir);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0]["method"], "initialize");
    assert_eq!(requests[1]["method"], "session/resume");
    assert_eq!(requests[1]["params"]["sessionId"], NATIVE);
}

fn wire_requests(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join("acp-wire.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn list_accounts(host: &DynachoHost, provider: &str) -> ListAccountsRes {
    host.kernel
        .call_service(
            ACCOUNTS_SERVICE,
            LIST_ACCOUNTS,
            Payload::json(&json!({"provider_id": provider})).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn assert_quarantined(host: &DynachoHost) {
    let accounts = list_accounts(host, PROVIDER).await;
    let restricted = accounts.accounts.iter().find(|a| a.id == ACCOUNT).unwrap();
    assert_eq!(restricted.state, AccountState::Quarantined);
    assert!(
        restricted
            .reason
            .as_deref()
            .unwrap()
            .contains("Fixture HTTP 403 restricted")
    );
    let alternative = accounts
        .accounts
        .iter()
        .find(|a| a.id == ALTERNATIVE)
        .unwrap();
    assert_eq!(alternative.state, AccountState::Active);
}
