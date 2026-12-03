use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountState, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes,
    UPSERT_ACCOUNT, UpsertAccountReq,
};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::{services, topics};
use nacho_kernel::{Payload, PluginState};

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn boot_removes_legacy_agent_cli_runtime_and_routes_acp_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(dir.path().to_path_buf()),
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();
    {
        let host = DynachoHost::boot(&config).await.unwrap();
        // Reproduce storage left behind when the old ACP plugin did not unmount.
        let legacy = json!({ "target": {
            "id": dyna_acp_providers::RUNTIME_ID,
            "plugin_id": dyna_acp_providers::ID,
            "service": dyna_acp_providers::SERVICE,
            "label": "Agent CLI",
            "icon": "terminal",
            "description": "Legacy direct ACP runtime",
            "readiness": "ready"
        }});
        host.kernel
            .call_service(services::RUNTIMES, "register", Payload::json(&legacy).unwrap())
            .await
            .unwrap();
        assert!(has_direct_acp_runtime(&host).await);
        host.shutdown().await;
    }
    let host = DynachoHost::boot(&config).await.unwrap();
    let active = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .any(|p| p.id == dyna_acp_providers::ID && p.state == PluginState::Active);
    assert!(active, "dyna.acp-agent should be active after boot");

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
        account_id: None,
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
    assert_eq!(prof.account_id.as_deref(), Some("o1"));
    assert_eq!(prof.model_config.account_id.as_deref(), Some("o1"));
    assert_eq!(prof.external_loop_service, None);

    let acp = emit_pre_turn(&host, "antigravity", "gemini-3-pro").await;
    assert_eq!(acp.account_id.as_deref(), Some("a1"));
    assert_eq!(acp.model_config.account_id.as_deref(), Some("a1"));
    assert_eq!(
        acp.external_loop_service.as_deref(),
        Some(dyna_acp_providers::SERVICE)
    );

    host.shutdown().await;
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
        account_id: None,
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
