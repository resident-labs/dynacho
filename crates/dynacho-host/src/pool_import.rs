use std::path::{Path, PathBuf};

use dyna_model_pool::DynaModelPoolPlugin;
use dyna_model_pool::store::{
    AccountState, ImportAccount, ImportBatch, ImportPreference, SecretString, StoreError,
    TokenGrant, Vendor,
};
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

pub(crate) fn imported_path(path: &Path) -> PathBuf {
    let mut imported = path.as_os_str().to_owned();
    imported.push(IMPORTED_SUFFIX);
    PathBuf::from(imported)
}

pub(crate) async fn import_legacy_pool(
    plugin: &DynaModelPoolPlugin,
    path: &Path,
) -> Result<(), ImportError> {
    let batch = read_legacy_file(path).map_err(|source| ImportError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    if let Err(source) = plugin.import(batch).await
        && source != StoreError::AlreadyImported
    {
        return Err(ImportError::Import {
            path: path.to_path_buf(),
            source,
        });
    }
    let to = imported_path(path);
    std::fs::rename(path, &to).map_err(|source| ImportError::Rename {
        from: path.to_path_buf(),
        to,
        source,
    })?;
    Ok(())
}

fn read_legacy_file(path: &Path) -> Result<ImportBatch, ReadError> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut accounts = Vec::new();
    let mut stmt = db.prepare(
        "SELECT id, vendor, label, identity, state, access_token, refresh_token, expires_at,
                vendor_meta_json, quarantine_reason, updated_at
         FROM accounts
         ORDER BY id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let vendor: String = row.get(1)?;
        let state: String = row.get(4)?;
        accounts.push(ImportAccount {
            id: row.get(0)?,
            vendor: Vendor::parse(&vendor)?,
            label: row.get(2)?,
            identity: row.get(3)?,
            state: AccountState::parse(&state)?,
            grant: TokenGrant {
                access_token: SecretString::new(row.get::<_, String>(5)?),
                refresh_token: SecretString::new(row.get::<_, String>(6)?),
                expires_at: row.get(7)?,
            },
            vendor_meta_json: row.get(8)?,
            quarantine_reason: row.get(9)?,
            updated_at: row.get(10)?,
        });
    }
    drop(stmt);
    let mut preferences = Vec::new();
    let mut stmt =
        db.prepare("SELECT vendor, preferred_account_id FROM preferences ORDER BY vendor")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let vendor: String = row.get(0)?;
        preferences.push(ImportPreference {
            vendor: Vendor::parse(&vendor)?,
            account_id: row.get(1)?,
        });
    }
    Ok(ImportBatch {
        accounts,
        preferences,
    })
}
