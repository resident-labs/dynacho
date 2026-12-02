use dyna_accounts_contracts::{ACCOUNTS_SERVICE, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::{services, topics};
use nacho_kernel::{Payload, PluginState};

use super::*;

#[tokio::test]
async fn boot_mounts_agent_cli_registers_runtime_and_exposes_cli_account_providers() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());

    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let active = host
        .kernel
        .status()
        .plugins
        .into_iter()
        .any(|p| p.id == dyna_acp_providers::ID && p.state == PluginState::Active);
    assert!(active, "dyna.acp-agent should be active after boot");

    let runtimes: ListRuntimesRes = host
        .kernel
        .call_service(services::RUNTIMES, "list", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let target = runtimes
        .runtimes
        .iter()
        .find(|r| r.id == dyna_acp_providers::RUNTIME_ID)
        .expect("agent-cli runtime registered");
    assert_eq!(target.service, dyna_acp_providers::SERVICE);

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
