use dyna_session_contracts::SESSION_INBOX;
use nacho_contracts::services;

pub const ID: &str = "dyna.session-inbox";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = SESSION_INBOX;
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 4] = [
    services::STORAGE,
    services::RUNTIMES,
    services::PROVIDERS,
    services::SESSION,
];
pub const DEDUPE_NS: &str = "session_inbox_dedupe";
