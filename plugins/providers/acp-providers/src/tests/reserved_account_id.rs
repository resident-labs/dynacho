use dyna_accounts_contracts::{ReservedAccountId, SIGNIN_START};
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;

use super::*;

#[tokio::test]
async fn reconnect_to_reserved_account_is_refused_before_vendor_dispatch() {
    let provider = "fake-agy";
    let host = FakeHost::new();
    let state = test_state(
        "reserved_account_id",
        vec![FakeVendor::arc(provider, true)],
        Arc::default(),
    );
    let err = crate::api::dispatch(
        &state,
        &host,
        SIGNIN_START,
        json!({"provider_id": provider, "reconnect_account_id": format!(" {DEFAULT_ACCOUNT_ID} ")}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ReservedAccountId::CODE);
    assert!(err.message.contains("Sign in as a new account"));
    assert!(host.calls.lock().unwrap().is_empty());
    assert!(host.events.lock().unwrap().is_empty());

    // A non-reserved ID reaches FakeVendor's default sign-in handler instead.
    let err = crate::api::dispatch(
        &state,
        &host,
        SIGNIN_START,
        json!({"provider_id": provider, "reconnect_account_id": "provider_default"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "unsupported");
}
