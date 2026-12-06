use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.jobs";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_jobs";
pub const NAMESPACE: &str = "dyna.jobs";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 7] = [
    services::STORAGE,
    services::TIMER,
    services::TOOLS,
    services::SESSION,
    services::COMPUTE,
    SESSION_INBOX,
    SESSION_TREE,
];

pub const TOPIC_POLL: &str = "dyna.jobs.poll";
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const TOPIC_BOXED_TOOL_EXCLUSIONS: &str = "dyna.jobs.boxed_tool_exclusions";

pub const RUN_COMMAND: &str = "run_command";
pub const JOB: &str = "job";

pub const FOREGROUND_MS: i64 = 30_000;
pub const LAUNCH_WINDOW_MS: i64 = 60_000;
pub const LAUNCH_CLOCK_SKEW_MS: i64 = 5_000;
pub const SLICE_SECS: u64 = 2;
pub const GONE_RECHECK_MS: u64 = 500;
pub const POLL_LOCAL_MS: u64 = 2_000;
pub const WAKE_RETRY_MS: u64 = 10_000;
pub const TIMEOUT_CAP_MS: i64 = 7_200_000;
pub const MAX_RUNNING: usize = 8;
pub const KEEP_FINISHED: usize = 20;
pub const RESULT_TAIL: usize = 8 * 1024;
pub const WAKE_TAIL: usize = 2000;
pub const STATUS_TAIL: usize = 300;
pub const STATUS_TAIL_ONE: usize = 2000;
pub const OUTPUT_PAGE_BYTES: usize = 8 * 1024;

pub const JOB_PREFIX: &str = "job:";

pub fn job_key(id: &str) -> String {
    format!("{JOB_PREFIX}{id}")
}

pub fn terminal_key(id: &str) -> String {
    format!("terminal/{id}")
}

pub fn background_key(id: &str) -> String {
    format!("background/{id}")
}

pub fn wake_key(id: &str) -> String {
    format!("wake/{id}")
}

pub fn pending_prefix(session_id: &str) -> String {
    format!("pending/{session_id}/")
}

pub fn pending_key(session_id: &str, id: &str) -> String {
    format!("pending/{session_id}/{id}")
}

pub fn timer_id(id: &str) -> String {
    format!("{ID}.{id}")
}
