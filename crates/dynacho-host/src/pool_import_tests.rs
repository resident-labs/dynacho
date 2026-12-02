use std::path::{Path, PathBuf};

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountSummary, LIST_ACCOUNT_PROVIDERS, LIST_ACCOUNTS,
    ListAccountProvidersRes, ListAccountsRes,
};
use dyna_proxy_providers::store::NAMESPACE as POOL_NS;
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvListReq, KvListRes, KvPutReq};
use nacho_kernel::{Kernel, Payload};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;
use crate::pool_import::imported_path;

const ACCOUNTS_NS: &str = "dyna_accounts";
const ACP_NS: &str = "dyna_agent_cli";

struct TempDirs {
    nacho_db: PathBuf,
    legacy: PathBuf,
}

impl TempDirs {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("dynacho-pool-import-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            nacho_db: dir.join("nacho.sqlite"),
            legacy: dir.join("model-pool.sqlite"),
        }
    }
}

impl Drop for TempDirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.nacho_db.parent().unwrap());
    }
}

fn write_legacy_file(path: &Path) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE accounts (
            id TEXT PRIMARY KEY,
            vendor TEXT NOT NULL,
            label TEXT NOT NULL DEFAULT '',
            identity TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL,
            registration_epoch INTEGER NOT NULL DEFAULT 1,
            access_token TEXT NOT NULL,
            refresh_token TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            vendor_meta_json TEXT NOT NULL DEFAULT '{}',
            quarantine_reason TEXT,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE preferences (
            vendor TEXT PRIMARY KEY,
            preferred_account_id TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        INSERT INTO accounts VALUES
            ('legacy-1', 'claude', 'Claude', 'aria@example.com', 'active', 1,
             'sk-ant-access-1', 'refresh-1', 4102444800, '{\"organization\":\"org-1\"}', NULL, 1700),
            ('legacy-2', 'codex', 'Codex', 'aria@example.com', 'quarantined', 1,
             'access-2', 'refresh-2', 4102444800, '{}', 'invalid_grant', 1650);
        INSERT INTO preferences VALUES
            ('claude', 'legacy-1', 1700),
            ('codex', 'legacy-2', 1650);",
    )
    .unwrap();
}

async fn boot(dirs: &TempDirs) -> DynachoHost {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    DynachoHost::boot_with_legacy_pool(&dirs.nacho_db, &dirs.legacy, &plugins)
        .await
        .unwrap()
}

async fn accounts(host: &DynachoHost) -> Vec<AccountSummary> {
    let payload = host
        .kernel
        .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, Payload::empty())
        .await
        .unwrap();
    payload.parse_json::<ListAccountsRes>().unwrap().accounts
}

async fn kv_get(kernel: &Kernel, ns: &str, key: &str) -> Value {
    let out = kernel
        .call_service(
            services::STORAGE,
            "kv_get",
            Payload::json(&KvGetReq {
                namespace: ns.to_owned(),
                key: key.to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    out.parse_json::<Value>().unwrap()["value"].clone()
}

async fn kv_keys(kernel: &Kernel, ns: &str) -> Vec<String> {
    let out = kernel
        .call_service(
            services::STORAGE,
            "kv_list",
            Payload::json(&KvListReq {
                namespace: ns.to_owned(),
                prefix: String::new(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let mut keys: Vec<String> = out
        .parse_json::<KvListRes>()
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.key)
        .collect();
    keys.sort();
    keys
}

async fn kv_put(kernel: &Kernel, ns: &str, key: &str, value: Value) {
    let req = KvPutReq {
        namespace: ns.to_owned(),
        key: key.to_owned(),
        value,
    };
    kernel
        .call_service(services::STORAGE, "kv_put", Payload::json(&req).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_legacy_file_is_imported_once_and_renamed() {
    let dirs = TempDirs::new("once");
    write_legacy_file(&dirs.legacy);

    let host = boot(&dirs).await;
    let list = accounts(&host).await;
    assert_eq!(list.len(), 1);
    assert!(list.iter().all(|a| a.id != "legacy-1"));
    let codex = list.iter().find(|a| a.id == "legacy-2").unwrap();
    assert_eq!(codex.provider_id, "openai");
    assert_eq!(codex.reason.as_deref(), Some("invalid_grant"));
    assert_eq!(kv_get(&host.kernel, ACCOUNTS_NS, "preferred:anthropic").await, Value::Null);
    assert_eq!(kv_get(&host.kernel, ACCOUNTS_NS, "preferred:openai").await, json!("legacy-2"));
    assert!(!dirs.legacy.exists());
    assert!(imported_path(&dirs.legacy).exists());
    assert_eq!(kv_get(&host.kernel, POOL_NS, "grant:legacy-1").await, Value::Null);
    let grant = kv_get(&host.kernel, POOL_NS, "grant:legacy-2").await;
    assert_eq!(grant["access_token"], "access-2");
    host.shutdown().await;
}

#[tokio::test]
async fn a_legacy_file_left_in_place_after_an_import_counts_as_done() {
    let dirs = TempDirs::new("done");
    write_legacy_file(&dirs.legacy);
    let first = boot(&dirs).await;
    first.shutdown().await;

    write_legacy_file(&dirs.legacy);
    let second = boot(&dirs).await;
    assert_eq!(accounts(&second).await.len(), 1);
    assert!(!dirs.legacy.exists());
    assert!(imported_path(&dirs.legacy).exists());
    second.shutdown().await;
}

#[tokio::test]
async fn a_file_that_cannot_be_read_is_left_alone_and_the_host_still_boots() {
    let dirs = TempDirs::new("broken");
    std::fs::write(&dirs.legacy, b"not a database").unwrap();

    let host = boot(&dirs).await;
    assert!(accounts(&host).await.is_empty());
    assert!(dirs.legacy.exists());
    assert!(!imported_path(&dirs.legacy).exists());
    host.shutdown().await;
}

async fn seed_demo_sqlite(nacho_db: &Path) {
    let (kernel, _rpc) = nacho_host_local::boot_full_kernel_with_options(Some(nacho_db), false)
        .await
        .unwrap();
    for (id, vendor) in [("c1", "claude"), ("o1", "codex"), ("g1", "opencode-go")] {
        kv_put(
            &kernel,
            POOL_NS,
            &format!("account:{id}"),
            json!({ "id": id, "vendor": vendor, "label": id, "identity": format!("{id}@test"), "created_at": 100 }),
        )
        .await;
        kv_put(
            &kernel,
            POOL_NS,
            &format!("state:{id}"),
            json!({ "state": "active", "reason": null, "updated_at": 150 }),
        )
        .await;
        kv_put(
            &kernel,
            POOL_NS,
            &format!("grant:{id}"),
            json!({ "access_token": format!("tok-{id}"), "refresh_token": "r", "expires_at": 9999 }),
        )
        .await;
    }
    kv_put(&kernel, POOL_NS, "preferred:claude", json!("c1")).await;
    kv_put(
        &kernel,
        POOL_NS,
        "affinity:s1:claude",
        json!({ "account_id": "c1", "pinned_at": 200 }),
    )
    .await;
    kv_put(
        &kernel,
        ACP_NS,
        "acct:agy-1",
        json!({ "id": "agy-1", "provider_id": "antigravity", "label": "Agy 1", "identity": "a@g", "state": "active", "preferred": true }),
    )
    .await;
    kv_put(
        &kernel,
        ACP_NS,
        "acct:vibe-1",
        json!({ "id": "vibe-1", "provider_id": "mistral-vibe", "label": "Vibe 1", "identity": "a@m", "state": "active", "preferred": false }),
    )
    .await;
    kv_put(&kernel, ACP_NS, "avoid_until:agy-1", json!(4_102_444_800_i64)).await;
    kv_put(&kernel, ACP_NS, "affinity:s2", json!("agy-1")).await;
    kv_put(&kernel, ACP_NS, "acp_sid:s2", json!({ "account_id": "agy-1", "acp_session_id": "acp-1" })).await;
}

#[tokio::test]
async fn e2e_demo_migration_moves_accounts_deletes_old_keys_and_is_idempotent() {
    let dirs = TempDirs::new("e2e-demo");
    seed_demo_sqlite(&dirs.nacho_db).await;

    let host = boot(&dirs).await;
    let list = accounts(&host).await;
    assert_eq!(list.len(), 5);
    let providers: ListAccountProvidersRes = host
        .kernel
        .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNT_PROVIDERS, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(providers.providers.len(), 5);

    let pool_keys = kv_keys(&host.kernel, POOL_NS).await;
    assert_eq!(pool_keys, vec!["grant:c1", "grant:g1", "grant:o1"]);
    assert_eq!(kv_keys(&host.kernel, ACP_NS).await, vec!["acp_sid:s2"]);
    assert_eq!(kv_get(&host.kernel, ACCOUNTS_NS, "preferred:anthropic").await, json!("c1"));
    assert_eq!(kv_get(&host.kernel, ACCOUNTS_NS, "preferred:antigravity").await, json!("agy-1"));
    assert!(kv_get(&host.kernel, ACCOUNTS_NS, "limit:agy-1").await.is_object());
    host.shutdown().await;

    let reboot = boot(&dirs).await;
    assert_eq!(accounts(&reboot).await.len(), 5);
    reboot.shutdown().await;
}
