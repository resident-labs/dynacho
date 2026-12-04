#[cfg(any(feature = "native", test))]
use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.jobs";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_jobs";
pub const NAMESPACE: &str = "dyna.jobs";
pub const LINK_CLIENT_SERVICE: &str = "service.dyna_link_client";

pub const PROVIDES: [&str; 1] = [SERVICE];
#[cfg(any(feature = "native", test))]
pub const REQUIRES: [&str; 10] = [
    services::STORAGE,
    services::TIMER,
    services::TOOLS,
    services::SHELL_LOCAL,
    services::PROJECTS,
    services::SESSION,
    services::RUNTIMES,
    services::CODEMODE,
    SESSION_INBOX,
    SESSION_TREE,
];
pub const GUEST_REQUIRES: [&str; 5] = [
    services::STORAGE,
    services::TIMER,
    services::TOOLS,
    services::SHELL_LOCAL,
    services::PROJECTS,
];

pub const TOPIC_POLL: &str = "dyna.jobs.poll";
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";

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

pub fn timer_id(id: &str) -> String {
    format!("{ID}.{id}")
}
