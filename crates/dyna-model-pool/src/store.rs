use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const SCHEMA_SQL: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;

CREATE TABLE IF NOT EXISTS accounts (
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

CREATE TABLE IF NOT EXISTS session_affinity (
    session_id TEXT NOT NULL,
    vendor TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    pinned_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, vendor)
);

CREATE TABLE IF NOT EXISTS preferences (
    vendor TEXT PRIMARY KEY,
    preferred_account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    updated_at INTEGER NOT NULL
);
";

const SELECT_ACCOUNT_COLS: &str = "
SELECT id, vendor, label, identity, state, registration_epoch,
       access_token, refresh_token, expires_at, vendor_meta_json,
       quarantine_reason, updated_at
FROM accounts
";

#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Claude,
    Codex,
}

impl Vendor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            other => Err(StoreError::InvalidVendor(other.to_owned())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Staged,
    Active,
    Quarantined,
    SignInExpired,
}

impl AccountState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Active => "active",
            Self::Quarantined => "quarantined",
            Self::SignInExpired => "sign_in_expired",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "staged" => Ok(Self::Staged),
            "active" => Ok(Self::Active),
            "quarantined" => Ok(Self::Quarantined),
            "sign_in_expired" => Ok(Self::SignInExpired),
            other => Err(StoreError::Sqlite(format!("unknown account state: {other}"))),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TokenGrant {
    pub access_token: SecretString,
    pub refresh_token: SecretString,
    pub expires_at: i64,
}

impl fmt::Debug for TokenGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenGrant")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub id: String,
    pub vendor: Vendor,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    pub registration_epoch: u64,
    pub grant: TokenGrant,
    pub vendor_meta_json: String,
    pub quarantine_reason: Option<String>,
    pub updated_at: i64,
}

impl fmt::Debug for AccountRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountRecord")
            .field("id", &self.id)
            .field("vendor", &self.vendor)
            .field("label", &self.label)
            .field("identity", &self.identity)
            .field("state", &self.state)
            .field("registration_epoch", &self.registration_epoch)
            .field("grant", &self.grant)
            .field("quarantine_reason", &self.quarantine_reason)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl AccountRecord {
    pub fn summary(&self) -> AccountSummary {
        AccountSummary {
            id: self.id.clone(),
            vendor: self.vendor,
            label: self.label.clone(),
            identity: self.identity.clone(),
            state: self.state,
            registration_epoch: self.registration_epoch,
            expires_at: self.grant.expires_at,
            quarantine_reason: self.quarantine_reason.clone(),
            updated_at: self.updated_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub id: String,
    pub vendor: Vendor,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    pub registration_epoch: u64,
    pub expires_at: i64,
    pub quarantine_reason: Option<String>,
    pub updated_at: i64,
}

#[derive(Clone)]
pub struct NewAccount {
    pub id: String,
    pub vendor: Vendor,
    pub label: String,
    pub identity: String,
    pub grant: TokenGrant,
    pub vendor_meta_json: String,
}

impl fmt::Debug for NewAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewAccount")
            .field("id", &self.id)
            .field("vendor", &self.vendor)
            .field("label", &self.label)
            .field("identity", &self.identity)
            .field("grant", &self.grant)
            .finish()
    }
}

#[derive(Clone)]
pub struct ReconnectRequest {
    pub id: String,
    pub expected_identity: String,
    pub grant: TokenGrant,
    pub vendor_meta_json: Option<String>,
    pub now: i64,
}

impl fmt::Debug for ReconnectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReconnectRequest")
            .field("id", &self.id)
            .field("expected_identity", &self.expected_identity)
            .field("grant", &self.grant)
            .field("now", &self.now)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct QuarantineRequest {
    pub id: String,
    pub expected_epoch: u64,
    pub state: AccountState,
    pub reason: String,
    pub now: i64,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("store io error: {0}")]
    Io(String),

    #[error("store sqlite error: {0}")]
    Sqlite(String),

    #[error("account '{0}' not found")]
    NotFound(String),

    #[error("account '{id}' has state '{actual}', expected '{expected}'")]
    InvalidState {
        id: String,
        expected: &'static str,
        actual: String,
    },

    #[error("account '{id}' registration epoch mismatch: expected {expected}, actual {actual}")]
    EpochMismatch {
        id: String,
        expected: u64,
        actual: u64,
    },

    #[error("account '{id}' reconnect identity mismatch")]
    IdentityMismatch { id: String },

    #[error("account '{account_id}' does not belong to vendor '{vendor}'")]
    VendorMismatch {
        account_id: String,
        vendor: &'static str,
    },

    #[error("invalid vendor '{0}'")]
    InvalidVendor(String),

    #[error("store lock poisoned")]
    LockPoisoned,
}

pub struct PoolStore {
    conn: Mutex<Connection>,
    published: RwLock<HashMap<String, AccountRecord>>,
    db_path: Option<PathBuf>,
    sidecars_tightened: AtomicBool,
}

impl PoolStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        prepare_private_file(path)?;
        let conn = Connection::open(path).map_err(sqlite_err)?;
        let store = Self::from_connection(conn, Some(path.to_path_buf()))?;
        tighten_wal_sidecars(path)?;
        Ok(store)
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(sqlite_err)?;
        Self::from_connection(conn, None)
    }

    fn from_connection(conn: Connection, db_path: Option<PathBuf>) -> Result<Self, StoreError> {
        conn.execute_batch(SCHEMA_SQL).map_err(sqlite_err)?;
        let loaded = load_all_accounts(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            published: RwLock::new(loaded),
            db_path,
            sidecars_tightened: AtomicBool::new(false),
        })
    }

    fn ensure_sidecars_private(&self) -> Result<(), StoreError> {
        let Some(path) = self.db_path.as_deref() else {
            return Ok(());
        };
        if !self.sidecars_tightened.swap(true, Ordering::AcqRel) {
            tighten_wal_sidecars(path)?;
        }
        Ok(())
    }

    fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.conn.lock().map_err(|_| StoreError::LockPoisoned)
    }

    fn publish_record(&self, record: &AccountRecord) -> Result<(), StoreError> {
        self.ensure_sidecars_private()?;
        let mut cache = self.published.write().map_err(|_| StoreError::LockPoisoned)?;
        cache.insert(record.id.clone(), record.clone());
        Ok(())
    }

    pub fn stage_account(&self, new: NewAccount, now: i64) -> Result<AccountRecord, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let meta = if new.vendor_meta_json.trim().is_empty() {
            "{}".to_owned()
        } else {
            new.vendor_meta_json
        };
        tx.execute(
            "INSERT INTO accounts (
                id, vendor, label, identity, state, registration_epoch,
                access_token, refresh_token, expires_at, vendor_meta_json,
                quarantine_reason, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9, NULL, ?10)",
            params![
                new.id,
                new.vendor.as_str(),
                new.label,
                new.identity,
                AccountState::Staged.as_str(),
                new.grant.access_token.expose(),
                new.grant.refresh_token.expose(),
                new.grant.expires_at,
                meta,
                now,
            ],
        )
        .map_err(sqlite_err)?;
        let record = fetch_account_tx(&tx, &new.id)?;
        tx.commit().map_err(sqlite_err)?;
        self.publish_record(&record)?;
        Ok(record)
    }

    pub fn activate_account(&self, id: &str, now: i64) -> Result<AccountRecord, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let current = fetch_account_tx(&tx, id)?;
        if current.state != AccountState::Staged {
            return Err(StoreError::InvalidState {
                id: id.to_owned(),
                expected: AccountState::Staged.as_str(),
                actual: current.state.as_str().to_owned(),
            });
        }
        tx.execute(
            "UPDATE accounts SET state = ?1, quarantine_reason = NULL, updated_at = ?2 WHERE id = ?3",
            params![AccountState::Active.as_str(), now, id],
        )
        .map_err(sqlite_err)?;
        let updated = fetch_account_tx(&tx, id)?;
        tx.commit().map_err(sqlite_err)?;
        self.publish_record(&updated)?;
        Ok(updated)
    }

    pub fn save_refreshed_grant(
        &self,
        id: &str,
        expected_epoch: u64,
        grant: TokenGrant,
        now: i64,
    ) -> Result<AccountRecord, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let current = fetch_account_tx(&tx, id)?;
        if current.registration_epoch != expected_epoch {
            return Err(StoreError::EpochMismatch {
                id: id.to_owned(),
                expected: expected_epoch,
                actual: current.registration_epoch,
            });
        }
        tx.execute(
            "UPDATE accounts
             SET access_token = ?1, refresh_token = ?2, expires_at = ?3, updated_at = ?4
             WHERE id = ?5 AND registration_epoch = ?6",
            params![
                grant.access_token.expose(),
                grant.refresh_token.expose(),
                grant.expires_at,
                now,
                id,
                epoch_to_i64(expected_epoch)?,
            ],
        )
        .map_err(sqlite_err)?;
        let updated = fetch_account_tx(&tx, id)?;
        tx.commit().map_err(sqlite_err)?;
        self.publish_record(&updated)?;
        Ok(updated)
    }

    pub fn reconnect_account(&self, req: ReconnectRequest) -> Result<AccountRecord, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let current = fetch_account_tx(&tx, &req.id)?;
        if !identities_match(&current.identity, &req.expected_identity) {
            return Err(StoreError::IdentityMismatch { id: req.id });
        }
        let next_epoch = current.registration_epoch.saturating_add(1);
        let next_meta = req.vendor_meta_json.unwrap_or(current.vendor_meta_json);
        let next_identity = if current.identity.trim().is_empty() {
            req.expected_identity
        } else {
            current.identity
        };
        tx.execute(
            "UPDATE accounts
             SET identity = ?1, state = ?2, registration_epoch = ?3,
                 access_token = ?4, refresh_token = ?5, expires_at = ?6,
                 vendor_meta_json = ?7, quarantine_reason = NULL, updated_at = ?8
             WHERE id = ?9",
            params![
                next_identity,
                AccountState::Active.as_str(),
                epoch_to_i64(next_epoch)?,
                req.grant.access_token.expose(),
                req.grant.refresh_token.expose(),
                req.grant.expires_at,
                next_meta,
                req.now,
                req.id,
            ],
        )
        .map_err(sqlite_err)?;
        let updated = fetch_account_tx(&tx, &req.id)?;
        tx.commit().map_err(sqlite_err)?;
        self.publish_record(&updated)?;
        Ok(updated)
    }

    pub fn quarantine_account(&self, req: QuarantineRequest) -> Result<AccountRecord, StoreError> {
        if req.state != AccountState::Quarantined && req.state != AccountState::SignInExpired {
            return Err(StoreError::InvalidState {
                id: req.id,
                expected: "quarantined_or_sign_in_expired",
                actual: req.state.as_str().to_owned(),
            });
        }
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let current = fetch_account_tx(&tx, &req.id)?;
        if current.registration_epoch != req.expected_epoch {
            return Err(StoreError::EpochMismatch {
                id: req.id,
                expected: req.expected_epoch,
                actual: current.registration_epoch,
            });
        }
        tx.execute(
            "UPDATE accounts
             SET state = ?1, quarantine_reason = ?2, updated_at = ?3
             WHERE id = ?4 AND registration_epoch = ?5",
            params![
                req.state.as_str(),
                req.reason,
                req.now,
                req.id,
                epoch_to_i64(req.expected_epoch)?,
            ],
        )
        .map_err(sqlite_err)?;
        let updated = fetch_account_tx(&tx, &req.id)?;
        tx.commit().map_err(sqlite_err)?;
        self.publish_record(&updated)?;
        Ok(updated)
    }

    pub fn update_vendor_meta(
        &self,
        id: &str,
        expected_epoch: u64,
        vendor_meta_json: String,
        now: i64,
    ) -> Result<AccountRecord, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let current = fetch_account_tx(&tx, id)?;
        if current.registration_epoch != expected_epoch {
            return Err(StoreError::EpochMismatch {
                id: id.to_owned(),
                expected: expected_epoch,
                actual: current.registration_epoch,
            });
        }
        tx.execute(
            "UPDATE accounts SET vendor_meta_json = ?1, updated_at = ?2 WHERE id = ?3 AND registration_epoch = ?4",
            params![vendor_meta_json, now, id, epoch_to_i64(expected_epoch)?],
        )
        .map_err(sqlite_err)?;
        let updated = fetch_account_tx(&tx, id)?;
        tx.commit().map_err(sqlite_err)?;
        self.publish_record(&updated)?;
        Ok(updated)
    }

    pub fn delete_account(&self, id: &str) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let deleted = tx
            .execute("DELETE FROM accounts WHERE id = ?1", params![id])
            .map_err(sqlite_err)?;
        if deleted == 0 {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        tx.commit().map_err(sqlite_err)?;
        let mut cache = self.published.write().map_err(|_| StoreError::LockPoisoned)?;
        cache.remove(id);
        Ok(())
    }

    pub fn get_account(&self, id: &str) -> Result<Option<AccountRecord>, StoreError> {
        let cache = self.published.read().map_err(|_| StoreError::LockPoisoned)?;
        Ok(cache.get(id).cloned())
    }

    pub fn list_accounts(&self, vendor: Option<Vendor>) -> Result<Vec<AccountRecord>, StoreError> {
        let cache = self.published.read().map_err(|_| StoreError::LockPoisoned)?;
        let mut out: Vec<AccountRecord> = cache
            .values()
            .filter(|acc| vendor.is_none_or(|v| acc.vendor == v))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn list_summaries(&self, vendor: Option<Vendor>) -> Result<Vec<AccountSummary>, StoreError> {
        Ok(self
            .list_accounts(vendor)?
            .iter()
            .map(AccountRecord::summary)
            .collect())
    }

    pub fn get_session_affinity(
        &self,
        session_id: &str,
        vendor: Vendor,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.lock_conn()?;
        conn.query_row(
            "SELECT account_id FROM session_affinity WHERE session_id = ?1 AND vendor = ?2",
            params![session_id, vendor.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_err)
    }

    pub fn set_session_affinity(
        &self,
        session_id: &str,
        vendor: Vendor,
        account_id: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let account = fetch_account_tx(&tx, account_id)?;
        if account.vendor != vendor {
            return Err(StoreError::VendorMismatch {
                account_id: account_id.to_owned(),
                vendor: vendor.as_str(),
            });
        }
        tx.execute(
            "INSERT INTO session_affinity (session_id, vendor, account_id, pinned_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session_id, vendor)
             DO UPDATE SET account_id = excluded.account_id, pinned_at = excluded.pinned_at",
            params![session_id, vendor.as_str(), account_id, now],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)
    }

    pub fn clear_session_affinity(
        &self,
        session_id: &str,
        vendor: Vendor,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        tx.execute(
            "DELETE FROM session_affinity WHERE session_id = ?1 AND vendor = ?2",
            params![session_id, vendor.as_str()],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)
    }

    pub fn get_preference(&self, vendor: Vendor) -> Result<Option<String>, StoreError> {
        let conn = self.lock_conn()?;
        conn.query_row(
            "SELECT preferred_account_id FROM preferences WHERE vendor = ?1",
            params![vendor.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_err)
    }

    pub fn set_preference(
        &self,
        vendor: Vendor,
        account_id: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let account = fetch_account_tx(&tx, account_id)?;
        if account.vendor != vendor {
            return Err(StoreError::VendorMismatch {
                account_id: account_id.to_owned(),
                vendor: vendor.as_str(),
            });
        }
        tx.execute(
            "INSERT INTO preferences (vendor, preferred_account_id, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(vendor)
             DO UPDATE SET preferred_account_id = excluded.preferred_account_id,
                           updated_at = excluded.updated_at",
            params![vendor.as_str(), account_id, now],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)
    }

    pub fn clear_preference(&self, vendor: Vendor) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        tx.execute(
            "DELETE FROM preferences WHERE vendor = ?1",
            params![vendor.as_str()],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)
    }

    #[cfg(test)]
    pub(crate) fn exec_raw(&self, sql: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        conn.execute_batch(sql).map_err(sqlite_err)
    }
}

fn sqlite_err(err: rusqlite::Error) -> StoreError {
    StoreError::Sqlite(err.to_string())
}

fn epoch_to_i64(epoch: u64) -> Result<i64, StoreError> {
    i64::try_from(epoch).map_err(|_| StoreError::Sqlite("registration epoch overflow".to_owned()))
}

fn identities_match(saved: &str, incoming: &str) -> bool {
    let left = saved.trim();
    let right = incoming.trim();
    if left.is_empty() {
        return !right.is_empty();
    }
    !right.is_empty() && left.eq_ignore_ascii_case(right)
}

fn load_all_accounts(conn: &Connection) -> Result<HashMap<String, AccountRecord>, StoreError> {
    let mut stmt = conn.prepare(SELECT_ACCOUNT_COLS).map_err(sqlite_err)?;
    let rows = stmt
        .query_map([], row_to_account)
        .map_err(sqlite_err)?;
    let mut out = HashMap::new();
    for row in rows {
        let record = row.map_err(sqlite_err)?;
        out.insert(record.id.clone(), record);
    }
    Ok(out)
}

fn fetch_account_tx(tx: &Transaction<'_>, id: &str) -> Result<AccountRecord, StoreError> {
    let query = format!("{SELECT_ACCOUNT_COLS} WHERE id = ?1");
    tx.query_row(&query, params![id], row_to_account)
        .optional()
        .map_err(sqlite_err)?
        .ok_or_else(|| StoreError::NotFound(id.to_owned()))
}

fn row_to_account(row: &Row<'_>) -> rusqlite::Result<AccountRecord> {
    let vendor_raw: String = row.get(1)?;
    let state_raw: String = row.get(4)?;
    let epoch_raw: i64 = row.get(5)?;
    let vendor = Vendor::parse(&vendor_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let state = AccountState::parse(&state_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let registration_epoch = u64::try_from(epoch_raw).unwrap_or(1);
    Ok(AccountRecord {
        id: row.get(0)?,
        vendor,
        label: row.get(2)?,
        identity: row.get(3)?,
        state,
        registration_epoch,
        grant: TokenGrant {
            access_token: SecretString::new(row.get::<_, String>(6)?),
            refresh_token: SecretString::new(row.get::<_, String>(7)?),
            expires_at: row.get(8)?,
        },
        vendor_meta_json: row.get(9)?,
        quarantine_reason: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

fn prepare_private_file(path: &Path) -> Result<(), StoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| StoreError::Io(e.to_string()))?;
    }
    #[cfg(unix)]
    {
        use std::fs::{OpenOptions, Permissions};
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| StoreError::Io(e.to_string()))?;
        std::fs::set_permissions(path, Permissions::from_mode(0o600))
            .map_err(|e| StoreError::Io(e.to_string()))?;
    }
    Ok(())
}

fn tighten_wal_sidecars(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt;

        for suffix in ["-wal", "-shm"] {
            let mut raw = path.as_os_str().to_os_string();
            raw.push(suffix);
            let sidecar = PathBuf::from(raw);
            if sidecar.exists() {
                std::fs::set_permissions(&sidecar, Permissions::from_mode(0o600))
                    .map_err(|e| StoreError::Io(e.to_string()))?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
