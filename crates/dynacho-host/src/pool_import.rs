use std::path::{Path, PathBuf};

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, IMPORT_ACCOUNTS, ImportAccountEntry, ImportAccountsReq, ImportPreferenceEntry,
};
use dyna_proxy_providers::DynaModelPoolPlugin;
use dyna_proxy_providers::store::{
    ImportGrant, SecretString, StoreError, TokenGrant, Vendor, parse_account_state,
};
use nacho_kernel::{Kernel, KernelError, Payload};
use rusqlite::{Connection, OpenFlags};
use thiserror::Error;

const IMPORTED_SUFFIX: &str = ".imported";

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("reading the legacy model-pool file {path} failed: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: ReadError,
    },
    #[error("importing the legacy model-pool file {path} failed: {source}")]
    Import {
        path: PathBuf,
        #[source]
        source: StoreError,
    },
    #[error("importing legacy accounts metadata {path} failed: {source}")]
    Accounts {
        path: PathBuf,
        #[source]
        source: KernelError,
    },
    #[error("renaming the imported model-pool file {from} to {to} failed: {source}")]
    Rename {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Error)]
pub enum ReadError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Invalid(#[from] StoreError),
}

struct LegacyPoolData {
    grants: Vec<ImportGrant>,
    accounts: ImportAccountsReq,
}

pub(crate) fn imported_path(path: &Path) -> PathBuf {
    let mut imported = path.as_os_str().to_owned();
    imported.push(IMPORTED_SUFFIX);
    PathBuf::from(imported)
}

pub(crate) async fn import_legacy_pool(
    kernel: &Kernel,
    plugin: &DynaModelPoolPlugin,
    path: &Path,
) -> Result<(), ImportError> {
    let data = read_legacy_file(path).map_err(|source| ImportError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut imported_now = true;
    if let Err(source) = plugin.import_grants(&data.grants).await {
        if source == StoreError::AlreadyImported {
            imported_now = false;
        } else {
            return Err(ImportError::Import {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    if imported_now {
        let payload = Payload::json(&data.accounts).map_err(|source| ImportError::Accounts {
            path: path.to_path_buf(),
            source,
        })?;
        kernel
            .call_service(ACCOUNTS_SERVICE, IMPORT_ACCOUNTS, payload)
            .await
            .map_err(|source| ImportError::Accounts {
                path: path.to_path_buf(),
                source,
            })?;
    }
    let to = imported_path(path);
    std::fs::rename(path, &to).map_err(|source| ImportError::Rename {
        from: path.to_path_buf(),
        to,
        source,
    })?;
    Ok(())
}

fn read_legacy_file(path: &Path) -> Result<LegacyPoolData, ReadError> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut grants = Vec::new();
    let mut accounts = Vec::new();
    let mut stmt = db.prepare(
        "SELECT id, vendor, label, identity, state, access_token, refresh_token, expires_at,
                vendor_meta_json, quarantine_reason, updated_at
         FROM accounts
         ORDER BY id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let raw_vendor = row.get::<_, String>(1)?;
        if is_removed_legacy_vendor(&raw_vendor) {
            continue;
        }
        let vendor = Vendor::parse(&raw_vendor)?;
        let state = parse_account_state(&row.get::<_, String>(4)?)?;
        let updated_at: i64 = row.get(10)?;
        grants.push(ImportGrant {
            id: id.clone(),
            grant: TokenGrant {
                access_token: SecretString::new(row.get::<_, String>(5)?),
                refresh_token: SecretString::new(row.get::<_, String>(6)?),
                expires_at: row.get(7)?,
            },
            vendor_meta_json: row.get(8)?,
            updated_at,
        });
        accounts.push(ImportAccountEntry {
            id,
            provider_id: vendor.provider_id().to_owned(),
            label: row.get(2)?,
            identity: row.get(3)?,
            state,
            reason: row.get(9)?,
            updated_at,
        });
    }
    let preferences = read_legacy_preferences(&db)?;
    Ok(LegacyPoolData {
        grants,
        accounts: ImportAccountsReq {
            accounts,
            preferences,
        },
    })
}

fn read_legacy_preferences(db: &Connection) -> Result<Vec<ImportPreferenceEntry>, ReadError> {
    let mut preferences = Vec::new();
    let mut stmt =
        db.prepare("SELECT vendor, preferred_account_id FROM preferences ORDER BY vendor")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let raw_vendor = row.get::<_, String>(0)?;
        if is_removed_legacy_vendor(&raw_vendor) {
            continue;
        }
        let vendor = Vendor::parse(&raw_vendor)?;
        preferences.push(ImportPreferenceEntry {
            provider_id: vendor.provider_id().to_owned(),
            account_id: row.get(1)?,
        });
    }
    Ok(preferences)
}

fn is_removed_legacy_vendor(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "claude" | "anthropic"
    )
}
