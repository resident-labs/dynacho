use nacho_contracts::services;

pub const ID: &str = "dyna.ops";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_ops";
pub const RESP_SERVICE: &str = "service.dyna_responsibilities";
pub const ROOMS_UI_SERVICE: &str = "service.dyna_rooms_ui";

pub const TOPIC_APPROVAL_CHECK: &str = "dyna.approval.check";
pub const TOPIC_APPROVAL_STATUS: &str = "dyna.approval.status";
pub const TOPIC_TRANSFERRED: &str = "responsibilities.transferred";
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const TOPIC_ROOMS_UI_READY: &str = "dyna.rooms_ui.ready";
pub const TOPIC_TICK: &str = "dyna.ops.tick";
pub const TICK_TIMER_ID: &str = "dyna.ops.tick";
pub const TICK_INTERVAL_MS: u64 = 60_000;

pub const TOPIC_OP_DECIDED: &str = "dyna.op.decided";
pub const TOPIC_OP_RAN: &str = "dyna.op.ran";
pub const TOPIC_QUESTION_ANSWERED: &str = "dyna.question.answered";
pub const TOPIC_QUESTION_WITHDRAWN: &str = "dyna.question.withdrawn";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];
