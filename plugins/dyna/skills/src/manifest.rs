use dyna_session_contracts::SESSION_TREE;
use nacho_contracts::services;

pub const ID: &str = "dyna.skills";
pub const SERVICE: &str = "service.dyna_skills";
pub const REQUIRES: [&str; 3] = [services::STORAGE, SESSION_TREE, services::TOOLS];
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const SYSTEM_PROMPT: &str = "agent.system_prompt";
pub const PRIORITY: i32 = 70;
