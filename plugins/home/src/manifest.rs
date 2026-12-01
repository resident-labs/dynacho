use nacho_contracts::services;

pub const ID: &str = "dyna.home";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_home";
pub const UI_SHELL: &str = "service.ui.shell";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 2] = [services::STORAGE, UI_SHELL];
