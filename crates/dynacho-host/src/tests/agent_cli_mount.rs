use dyna_accounts_contracts::{LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes};
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::services;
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
        .any(|p| p.id == dyna_agent_cli_plugin::ID && p.state == PluginState::Active);
    assert!(active, "dyna.agent-cli should be active after boot");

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
        .find(|r| r.id == dyna_agent_cli_plugin::RUNTIME_ID)
        .expect("agent-cli runtime registered");
    assert_eq!(target.service, dyna_agent_cli_plugin::SERVICE);

    let providers: ListAccountProvidersRes = host
        .kernel
        .call_service(
            dyna_agent_cli_plugin::manifest::POOL_SERVICE,
            LIST_ACCOUNT_PROVIDERS,
            Payload::empty(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    for id in ["antigravity", "mistral-vibe"] {
        let provider = providers
            .providers
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing account provider {id}"));
        assert_eq!(
            provider.runtime_id.as_deref(),
            Some(dyna_agent_cli_plugin::RUNTIME_ID)
        );
    }

    host.shutdown().await;
}
