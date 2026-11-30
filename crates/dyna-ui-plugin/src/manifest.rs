use nacho_contracts::services;

pub const ID: &str = "dyna.ui";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_ui";
pub const ROOMS_SERVICE: &str = "service.dyna_rooms";
pub const OPS_SERVICE: &str = "service.dyna_ops";
pub const SIDEBAR_SERVICE: &str = "service.ui.sidebar";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [services::STORAGE];
