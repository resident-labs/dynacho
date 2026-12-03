use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;

use super::*;

#[tokio::test]
async fn completion_refuses_wrong_vendor_credentials_without_falling_back() {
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
    ] {
        seed_account(&host, plugin.store(), id, vendor, id).await;
    }

    let mut req = complete_req("opencode-go", "glm-5.3", "session");
    for id in [Some("stale"), None] {
        req.config.account_id = id.map(str::to_owned);
        let result = plugin
            .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
            .await;
        assert!(
            matches!(result, Err(KernelError::Plugin { code, .. }) if code == "account_vendor_mismatch")
        );
    }
    req.config.account_id = Some("current".to_owned());
    let response: CompleteRes = plugin
        .invoke_service(SERVICE_NAME, "complete", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(response.content, "ok:current");
}
