use dyna_session_contracts::SESSION_TREE;
use nacho_contracts::services;

pub const ID: &str = "dyna.session-tree";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = SESSION_TREE;
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::SESSION];
pub const DEFAULT_SCOPE: &str = "default";
