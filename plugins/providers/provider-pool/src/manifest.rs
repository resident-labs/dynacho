use dyna_accounts_contracts::ACCOUNTS_SERVICE as ACCOUNTS_CONTRACT_SERVICE;
use nacho_contracts::services;

pub const ID: &str = "dyna.provider-pool";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_provider_pool";

pub const STORAGE_SERVICE: &str = services::STORAGE;
pub const ACCOUNTS_SERVICE: &str = ACCOUNTS_CONTRACT_SERVICE;
pub const SESSION_SERVICE: &str = services::SESSION;
pub const LOOP_SERVICE: &str = services::LOOP;

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 2] = [STORAGE_SERVICE, ACCOUNTS_SERVICE];

pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const PRE_TURN_PRIORITY: i32 = 5;
