use dyna_session_contracts::SESSION_INBOX;
use nacho_contracts::services;

pub const ID: &str = "dyna.jobs";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_jobs";
pub const NAMESPACE: &str = "dyna.jobs";
pub const LINK_CLIENT_SERVICE: &str = "service.dyna_link_client";
pub const OPS_SERVICE: &str = "service.dyna_ops";
pub const LINK_SERVICE: &str = "service.dyna_link";
pub const COMPUTE_HOSTS_SERVICE: &str = "service.compute_hosts";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 6] = [
    services::STORAGE,
    services::TIMER,
    services::TOOLS,
    services::SHELL_LOCAL,
    services::PROJECTS,
    SESSION_INBOX,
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
pub const TOPIC_LINK_READY: &str = "dyna.link.ready";

pub const RUN_COMMAND: &str = "run_command";
pub const JOB: &str = "job";

pub const FOREGROUND_MS: i64 = 30_000;
pub const SLICE_SECS: u64 = 2;
pub const GONE_RECHECK_MS: u64 = 500;
pub const POLL_LOCAL_MS: u64 = 2_000;
pub const POLL_REMOTE_MS: u64 = 5_000;
pub const WAKE_RETRY_MS: u64 = 10_000;
pub const TIMEOUT_CAP_MS: i64 = 7_200_000;
pub const HOST_DEFAULT_TIMEOUT_MS: i64 = 600_000;
pub const MAX_RUNNING: usize = 8;
pub const KEEP_FINISHED: usize = 20;
pub const RESULT_TAIL: usize = 8 * 1024;
pub const WAKE_TAIL: usize = 2000;
pub const STATUS_TAIL: usize = 300;
pub const STATUS_TAIL_ONE: usize = 2000;
pub const READ_CAP: usize = 45 * 1024;

pub const JOB_PREFIX: &str = "job:";

pub fn job_key(id: &str) -> String {
    format!("{JOB_PREFIX}{id}")
}

pub fn timer_id(id: &str) -> String {
    format!("{ID}.{id}")
}
