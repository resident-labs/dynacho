use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.github";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_github";
pub const NAMESPACE: &str = "dyna.github";
pub const RESPONSIBILITIES_SERVICE: &str = "service.dyna_responsibilities";
pub const OPS_SERVICE: &str = "service.dyna_ops";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 9] = [
    services::STORAGE,
    services::HTTP,
    services::TIMER,
    services::GITHUB,
    services::TOOLS,
    RESPONSIBILITIES_SERVICE,
    OPS_SERVICE,
    SESSION_TREE,
    SESSION_INBOX,
];

pub const TOPIC_TICK: &str = "dyna.github.tick";
pub const TOPIC_TRANSFERRED: &str = "responsibilities.transferred";
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const TOPIC_ROOM_DELETED: &str = "dyna.room.deleted";
pub const TOPIC_WORKSPACE_PREPARE: &str = "dyna.workspace.prepare";
pub const TOPIC_SYSTEM_PROMPT: &str = "agent.system_prompt";
pub const WORKSPACE_PREPARE_PRIORITY: i32 = 50;
pub const SYSTEM_PROMPT_PRIORITY: i32 = 50;
pub const TICK_TIMER_ID: &str = "dyna.github.tick";
pub const TICK_INTERVAL_MS: u64 = 60_000;

pub const KEY_PRS: &str = "prs";
pub const KEY_ISSUES: &str = "issues";
pub const KEY_REPOS: &str = "repos";
pub const KEY_POLL_STATUS: &str = "poll_status";
pub const KEY_ROOM_WATCHES: &str = "room_watches";
pub const GIT_TOKEN_PREFIX: &str = "git_token:";

pub fn git_token_key(session_id: &str) -> String {
    format!("{GIT_TOKEN_PREFIX}{session_id}")
}

pub fn feeds_key(repo: &str) -> String {
    format!("feeds:{repo}")
}

pub fn heads_key(repo: &str) -> String {
    format!("heads:{repo}")
}

pub fn item_key(repo: &str, number: i64) -> String {
    format!("{repo}#{number}")
}
