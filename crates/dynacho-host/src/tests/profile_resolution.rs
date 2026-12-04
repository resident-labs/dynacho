use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountProvider, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes,
    REGISTER_PROVIDER, REPORT_OUTCOME, ROUTING_SNAPSHOT, RoutingSnapshotRes, UNREGISTER_PLUGIN,
    UPSERT_ACCOUNT,
};
use nacho_contracts::services;
use nacho_contracts::session::CheckpointGetRes;
use nacho_kernel::{Kernel, KernelError};

use super::*;

const PROVIDER: &str = "antigravity";
const PROFILE: &str = "cli-profile";
const SESSION: &str = "fixture-profile-session";
const PINNED: &str = "account-a";
const ALTERNATIVE: &str = "account-b";

#[tokio::test]
async fn missing_profile_provider_does_not_replace_the_checkpoint_account() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let kernel = &host.kernel;
    let descriptor = seed_profile(kernel).await;
    let checkpoint = json!({
        "session_id": SESSION, "turn_id": 1, "step": 0, "max_steps": 10,
        "phase": { "phase": "failed", "error": "fixture quota" }, "messages": [],
        "model_config": { "provider": PROVIDER, "model": "fixture", "account_id": PINNED }
    });
    call(
        kernel,
        services::SESSION,
        "save_checkpoint",
        json!({
            "session_id": SESSION, "checkpoint": &checkpoint,
        }),
    )
    .await;
    assert_eq!(
        resolve(kernel).await.unwrap()["model_config"]["provider"],
        PROVIDER
    );

    call(
        kernel,
        ACCOUNTS_SERVICE,
        UNREGISTER_PLUGIN,
        json!({
            "plugin_id": dyna_acp_providers::ID,
        }),
    )
    .await;
    let err = resolve(kernel).await.unwrap_err();
    assert!(matches!(err, KernelError::Plugin { code, message }
        if code == "provider_not_found" && message.contains(PROVIDER)));
    assert_eq!(read_checkpoint(kernel).await, checkpoint);

    call(
        kernel,
        ACCOUNTS_SERVICE,
        REGISTER_PROVIDER,
        json!({
            "plugin_id": dyna_acp_providers::ID, "provider": descriptor,
        }),
    )
    .await;
    assert_eq!(
        resolve(kernel).await.unwrap()["model_config"]["provider"],
        PROVIDER
    );
    assert_eq!(read_checkpoint(kernel).await, checkpoint);
    assert_timed_refusal_and_eligible_alternative(kernel).await;
    host.shutdown().await;
}

async fn seed_profile(kernel: &Kernel) -> AccountProvider {
    let listed: ListAccountProvidersRes = call(
        kernel,
        ACCOUNTS_SERVICE,
        LIST_ACCOUNT_PROVIDERS,
        Value::Null,
    )
    .await
    .parse_json()
    .unwrap();
    let descriptor = listed
        .providers
        .into_iter()
        .find(|p| p.id == PROVIDER)
        .unwrap();
    for id in [PINNED, ALTERNATIVE] {
        call(
            kernel,
            ACCOUNTS_SERVICE,
            UPSERT_ACCOUNT,
            json!({
                "id": id, "provider_id": PROVIDER, "label": id, "identity": "fixture",
                "state": "active",
            }),
        )
        .await;
    }
    call(
        kernel,
        ACCOUNTS_SERVICE,
        REPORT_OUTCOME,
        json!({
            "provider_id": PROVIDER, "account_id": PINNED, "model": "fixture",
            "continuing": false,
            "outcome": { "kind": "quota_refusal", "retry_after_secs": 3600, "model_scoped": false },
        }),
    )
    .await;
    call(
        kernel,
        dyna_profiles::SERVICE,
        "create",
        json!({
            "profile": { "name": PROFILE, "provider": PROVIDER, "model": "fixture" },
        }),
    )
    .await;
    assert_timed_refusal_and_eligible_alternative(kernel).await;
    descriptor
}

async fn assert_timed_refusal_and_eligible_alternative(kernel: &Kernel) {
    let snapshot: RoutingSnapshotRes = call(
        kernel,
        ACCOUNTS_SERVICE,
        ROUTING_SNAPSHOT,
        json!({
            "provider_id": PROVIDER, "model": "fixture",
        }),
    )
    .await
    .parse_json()
    .unwrap();
    assert!(
        snapshot.accounts.iter().any(|row| {
            row.account_id == PINNED && row.state == "spent" && row.deadline.is_some()
        })
    );
    assert!(
        snapshot
            .accounts
            .iter()
            .any(|row| { row.account_id == ALTERNATIVE && row.rank.is_some() })
    );
}

async fn resolve(kernel: &Kernel) -> Result<Value, KernelError> {
    kernel
        .emit(
            "dyna.profiles.lookup",
            Payload::json(&json!({
                "method": "resolve", "name": PROFILE,
            }))
            .unwrap(),
        )
        .await?
        .parse_json()
}

async fn read_checkpoint(kernel: &Kernel) -> Value {
    let stored: CheckpointGetRes = call(
        kernel,
        services::SESSION,
        "get_checkpoint",
        json!({
            "session_id": SESSION,
        }),
    )
    .await
    .parse_json()
    .unwrap();
    stored.checkpoint.unwrap()
}

async fn call(kernel: &Kernel, service: &str, method: &str, body: Value) -> Payload {
    kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap()
}
