use nacho_contracts::services;

pub const ID: &str = "dyna.workflows";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_workflows";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 3] = [services::STORAGE, ROOMS_SERVICE, RESP_SERVICE];

pub const ROOMS_SERVICE: &str = "service.dyna_rooms";
pub const RESP_SERVICE: &str = "service.dyna_responsibilities";
pub const SUBS_SERVICE: &str = "service.dyna_subscriptions";
pub const LINK_SERVICE: &str = "service.dyna_link";
pub const SHELL_LOCAL_SERVICE: &str = "service.shell_local";

pub const ROOMS_PLUGIN_ID: &str = "dyna.rooms";
pub const SUBS_PLUGIN_ID: &str = "dyna.subscriptions";
pub const LINK_PLUGIN_ID: &str = "dyna.link";

pub const TOPIC_SESSION_STEP: &str = "session.step";
pub const TOPIC_SESSION_TURN_SETTLED: &str = "session.turn_settled";
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const TOPIC_RESP_TRANSFERRED: &str = "responsibilities.transferred";
pub const TOPIC_LINK_READY: &str = "dyna.link.ready";
pub const TOPIC_TICK: &str = "dyna.workflows.tick";
