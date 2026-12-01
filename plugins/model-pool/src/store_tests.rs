use serde_json::json;

use crate::store::{ImportGrant, SecretString, StoreError, TokenGrant};
use crate::test_support::TestHost;

fn grant(tok: &str, expires_at: i64) -> TokenGrant {
    TokenGrant {
        access_token: SecretString::new(tok),
        refresh_token: SecretString::new(format!("ref-{tok}")),
        expires_at,
    }
}

#[tokio::test]
async fn stores_only_grants_and_meta_and_ignores_legacy_keys() {
    let host = TestHost::new().await;
    host.seed(
        "account:legacy-1",
        json!({ "id": "legacy-1", "vendor": "claude", "label": "L", "identity": "x", "created_at": 1 }),
    );
    host.seed("state:legacy-1", json!({ "state": "active", "reason": null, "updated_at": 1 }));
    host.seed("preferred:claude", json!("legacy-1"));
    host.seed(
        "grant:acc-1",
        json!({ "access_token": "a1", "refresh_token": "r1", "expires_at": 5000 }),
    );
    host.seed("meta:acc-1", json!("{\"plan\":\"max\"}"));

    let store = host.store().await;
    let rec = store.get_account("acc-1").unwrap().unwrap();
    assert_eq!(rec.grant.access_token.expose(), "a1");
    assert_eq!(rec.vendor_meta_json, "{\"plan\":\"max\"}");
    assert!(store.get_account("legacy-1").unwrap().is_none());

    let keys = host.keys();
    assert!(keys.contains(&"account:legacy-1".to_owned()));
    assert!(keys.contains(&"state:legacy-1".to_owned()));
    assert!(keys.contains(&"preferred:claude".to_owned()));
}

#[tokio::test]
async fn put_save_delete_and_import_grants_round_trip() {
    let host = TestHost::new().await;
    let store = host.store().await;

    store
        .put_credentials("a1", grant("tok-1", 1000), "{\"k\":1}".to_owned())
        .await
        .unwrap();
    assert!(store.has_access_token("a1", &SecretString::new("tok-1")).unwrap());
    store.save_grant("a1", grant("tok-2", 2000)).await.unwrap();
    assert!(store.has_access_token("a1", &SecretString::new("tok-2")).unwrap());

    store.delete_credentials("a1").await.unwrap();
    assert!(store.get_account("a1").unwrap().is_none());

    let batch = vec![ImportGrant {
        id: "imp-1".to_owned(),
        grant: grant("imp-tok", 9000),
        vendor_meta_json: "{}".to_owned(),
        updated_at: 42,
    }];
    store.import_grants(&batch).await.unwrap();
    assert!(store.is_imported().unwrap());
    assert_eq!(
        store.import_grants(&batch).await.unwrap_err(),
        StoreError::AlreadyImported
    );
}
