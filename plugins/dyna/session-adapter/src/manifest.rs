use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.session-adapter";
pub const VERSION: &str = "0.1.0";
pub const PROVIDES: [&str; 2] = [SESSION_TREE, SESSION_INBOX];
pub const REQUIRES: [&str; 4] = [
    services::STORAGE,
    services::RUNTIMES,
    services::PROVIDERS,
    services::SESSION,
];
pub const DEFAULT_SCOPE: &str = "default";
pub const DEDUPE_NS: &str = "session_inbox_dedupe";
