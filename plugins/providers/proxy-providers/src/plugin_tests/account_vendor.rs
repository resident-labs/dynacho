use dyna_accounts_contracts::{SET_ACCOUNT_STATE, SetAccountStateReq};
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;

use super::*;

#[tokio::test]
async fn completion_refuses_unavailable_pins_without_falling_back() {
    let host = TestHost::new().await;
    let plugin = host
        .plugin(vec![
            Arc::new(MockAdapter::ok(Vendor::Codex)),
            Arc::new(MockAdapter::ok(Vendor::OpenCodeGo)),
        ])
        .await;
    for (id, vendor) in [
        ("stale", Vendor::Codex),
        (DEFAULT_ACCOUNT_ID, Vendor::Codex),
        ("current", Vendor::OpenCodeGo),
        ("quarantined", Vendor::OpenCodeGo),
    ] {
        seed_account(&host, plugin.store(), id, vendor, id).await;
    }

    host.kernel
        .call_service(
            dyna_accounts_contracts::ACCOUNTS_SERVICE,
            SET_ACCOUNT_STATE,
            Payload::json(&SetAccountStateReq {
                account_id: "quarantined".to_owned(),
                state: AccountState::Quarantined,
                reason: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();

    for (provider, model, pin) in [
        ("opencode-go", "glm-5.3", "stale"),
        ("openai", "gpt-5.3-codex", "current"),
        ("opencode-go", "glm-5.3", "quarantined"),
    ] {
        let mut req = complete_req(provider, model, "session");
        req.config.account_id = Some(pin.to_owned());
        let result = plugin
            .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
            .await;
        assert!(matches!(result, Err(KernelError::Plugin { code, message })
                if code == "account_pin_unavailable" && !message.contains(pin)));
    }
    for pin in [Some("current"), None, Some(DEFAULT_ACCOUNT_ID)] {
        let mut req = complete_req("opencode-go", "glm-5.3", "session");
        req.config.account_id = pin.map(str::to_owned);
        let response: CompleteRes = plugin
            .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(response.content, "ok:current");
    }
}
