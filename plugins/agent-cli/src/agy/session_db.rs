use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

use crate::agy::config::APP_DATA_DIR;

const ERROR_STEP_TYPE: i64 = 17;
const MAX_ERROR_PAYLOAD: i64 = 16 * 1024;

pub fn read_last_error_step(account_dir: &Path, acp_session_id: &str) -> Option<String> {
    if !is_valid_session_id(acp_session_id) {
        return None;
    }
    let db_path = verified_db_path(account_dir, acp_session_id)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&db_path, flags).ok()?;
    let _ = conn.execute_batch("PRAGMA query_only = 1; PRAGMA busy_timeout = 100;");
    if !has_steps_table(&conn) {
        return None;
    }
    let mut stmt = conn
        .prepare("SELECT step_type, substr(step_payload, 1, ?1) FROM steps ORDER BY idx DESC LIMIT 1")
        .ok()?;
    let mut rows = stmt.query([MAX_ERROR_PAYLOAD]).ok()?;
    let row = rows.next().ok()??;
    let step_type: i64 = row.get(0).ok()?;
    if step_type != ERROR_STEP_TYPE {
        return None;
    }
    extract_payload(row.get_ref(1).ok()?)
}

fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn verified_db_path(account_dir: &Path, acp_session_id: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(account_dir).ok()?;
    let segments = [
        APP_DATA_DIR.to_owned(),
        "conversations".to_owned(),
        format!("{acp_session_id}.db"),
    ];
    let mut cur = root;
    for (idx, seg) in segments.iter().enumerate() {
        cur = cur.join(seg);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        let is_last = idx + 1 == segments.len();
        if is_last && !meta.file_type().is_file() {
            return None;
        }
        if !is_last && !meta.file_type().is_dir() {
            return None;
        }
    }
    Some(cur)
}

fn has_steps_table(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'steps'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .is_ok()
}

fn extract_payload(val: ValueRef<'_>) -> Option<String> {
    match val {
        ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}
