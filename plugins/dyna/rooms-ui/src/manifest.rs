use nacho_contracts::services;

pub const ID: &str = "dyna.rooms-ui";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_rooms_ui";
pub const ROOMS_SERVICE: &str = "service.dyna_rooms";
pub const UI_SHELL: &str = "service.ui.shell";
pub const CONTEXT_SERVICE: &str = "service.dyna_context";
pub const OPS_SERVICE: &str = "service.dyna_ops";
pub const PROFILES_SERVICE: &str = "service.dyna_profiles";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 3] = [services::STORAGE, ROOMS_SERVICE, UI_SHELL];
