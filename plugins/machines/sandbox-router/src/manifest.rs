use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.sandbox-router";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.sandbox_router";
pub(crate) const ERR_NEEDS_VM: &str = "needs_vm";
pub(crate) const RUNTIME_ID: &str = "sandbox-router";
pub(crate) const HOST_FALLBACK_RUNTIME_ID: &str = "host";
pub(crate) const PROVIDES: [&str; 1] = [SERVICE];
pub(crate) const REQUIRES: [&str; 4] = [
    services::STORAGE,
    services::RUNTIMES,
    services::TIMER,
    services::TOOLS,
];
pub(crate) const NAMESPACE: &str = "sandbox_router";
pub(crate) const POLICY_KEY: &str = "policy";
pub(crate) const PIN_PREFIX: &str = "pin:";
pub(crate) const USAGE_PREFIX: &str = "usage:";
pub(crate) const TOPIC_TICK: &str = "sandbox_router.tick";
pub(crate) const TICK_TIMER_ID: &str = "sandbox_router.tick";
pub(crate) const TICK_INTERVAL_MS: u64 = 60_000;
