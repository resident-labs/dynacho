use nacho_contracts::services;

pub const ID: &str = "dyna.ui";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_ui";
pub const UI_SHELL: &str = "service.ui.shell";
pub const ROOMS_SERVICE: &str = "service.dyna_rooms";
pub const ROOMS_UI_SERVICE: &str = "service.dyna_rooms_ui";
pub const GITHUB_SERVICE: &str = "service.dyna_github";
pub const MARKETPLACE_SERVICE: &str = "service.dyna_marketplace";
pub const TOPIC_ROOM_PAUSED: &str = "dyna.room.paused";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 3] = [services::STORAGE, services::RUNTIMES, UI_SHELL];
