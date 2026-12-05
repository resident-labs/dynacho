use dyna_accounts_contracts::SET_ACCOUNT_STATE;
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;
use nacho_host_local::SqliteStoragePlugin;

use super::*;

pub(in super::super) async fn seed_legacy_default_account(path: &Path) -> Result<(), KernelError> {
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(SqliteStoragePlugin::open(path)?), Payload::empty())
        .await?;
    for (key, value) in [
        (
            format!("account:{DEFAULT_ACCOUNT_ID}"),
            json!({
                "id": DEFAULT_ACCOUNT_ID, "provider_id": PROVIDER_ID, "label": "Legacy ACP fixture",
                "identity": "default@local.test", "created_at": 1
            }),
        ),
        (
            format!("state:{DEFAULT_ACCOUNT_ID}"),
            json!({"state": "active", "updated_at": 1}),
        ),
    ] {
        kernel
            .call_service(
                services::STORAGE,
                "kv_put",
                Payload::json(&json!({"namespace": dyna_accounts::store::NAMESPACE, "key": key, "value": value}))?,
            )
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn mounted_ordinary_cli_profile_accepts_the_registered_default_account() -> TestResult {
    let (mounted, mut rx) = mount_case(Case::LegacyDefaultAccount, true, true, Some(CLI)).await?;
    let accounts = mounted
        ._data
        .path()
        .join("agent-cli")
        .join(PROVIDER_ID)
        .join("accounts");
    std::fs::create_dir_all(accounts.join("different-account"))?;
    let default_dir = accounts.join(DEFAULT_ACCOUNT_ID);
    assert!(!default_dir.exists());
    // Startup signs the credential-less fixture out; the mock CLI does not need credentials.
    write_account(
        &mounted,
        SET_ACCOUNT_STATE,
        json!({"account_id": DEFAULT_ACCOUNT_ID, "state": "active"}),
    )
    .await?;
    configure_cli(&mounted, None).await?;
    let sid = &mounted.session_id;
    post(&mounted, sid, HISTORY).await?;
    let event = settle(&mut rx, sid).await?;
    assert_eq!(event["outcome"], "completed", "{event}");
    assert_eq!(event["final_text"], "Fixture answered.");
    assert_eq!(owner(&mounted, sid).await?.account_id, DEFAULT_ACCOUNT_ID);
    assert!(default_dir.is_dir());
    let launches = launches(&mounted, sid)?;
    assert_eq!(launches.len(), 1);
    assert_ordinary(&list(&launches[0].descriptor).await?);
    mounted.host.shutdown().await;
    Ok(())
}
