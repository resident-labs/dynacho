use std::path::{Path, PathBuf};

use dyna_model_pool::{SERVICE_NAME, store::NAMESPACE};
use nacho_contracts::services;
use nacho_contracts::storage::KvGetReq;
use nacho_kernel::Payload;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::boot::DynachoHost;
use crate::config::PluginsConfig;
use crate::pool_import::imported_path;

const EXPIRES_2100: i64 = 4_102_444_800;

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
        INSERT INTO preferences VALUES ('claude', 'legacy-1', 1700);
        ",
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

async fn accounts(host: &DynachoHost) -> Vec<Value> {
    let payload = host
        .kernel
        .call_service(SERVICE_NAME, "list_accounts", Payload::empty())
        .await
        .unwrap();
    payload.parse_json().unwrap()
}

async fn preferred(host: &DynachoHost, vendor: &str) -> Value {
    let payload = host
        .kernel
        .call_service(
            SERVICE_NAME,
            "get_preference",
            Payload::json(&json!({ "vendor": vendor })).unwrap(),
        )
        .await
        .unwrap();
    let res: Value = payload.parse_json().unwrap();
    res["preferred_account_id"].clone()
}

#[tokio::test]
async fn a_legacy_file_is_imported_once_and_renamed() {
    let dirs = TempDirs::new("once");
    write_legacy_file(&dirs.legacy);

    let host = boot(&dirs).await;
    let accounts = accounts(&host).await;
    assert_eq!(accounts.len(), 2);
    let claude = accounts.iter().find(|a| a["id"] == "legacy-1").unwrap();
    assert_eq!(claude["vendor"], "claude");
    assert_eq!(claude["state"], "active");
    assert_eq!(claude["identity"], "aria@example.com");
    let codex = accounts.iter().find(|a| a["id"] == "legacy-2").unwrap();
    assert_eq!(codex["state"], "quarantined");
    assert_eq!(codex["quarantine_reason"], "invalid_grant");
    assert_eq!(preferred(&host, "claude").await, json!("legacy-1"));
    assert!(!dirs.legacy.exists(), "the file moves aside once imported");
    assert!(imported_path(&dirs.legacy).exists());
    let meta = host
        .kernel
        .call_service(
            services::STORAGE,
            "kv_get",
            Payload::json(&KvGetReq {
                namespace: NAMESPACE.to_owned(),
                key: "grant:legacy-1".to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let grant: serde_json::Value = meta.parse_json().unwrap();
    assert_eq!(grant["value"]["access_token"], "sk-ant-access-1");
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
    assert_eq!(accounts(&second).await.len(), 2);
    assert!(
        !dirs.legacy.exists(),
        "an already imported file is set aside"
    );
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
