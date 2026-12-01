use nacho_contracts::services;

pub(crate) const ID: &str = "dyna.rooms-client";
pub(crate) const VERSION: &str = "0.1.0";
pub(crate) const SERVICE: &str = "service.dyna_rooms_client";
pub(crate) const PROFILES_SERVICE: &str = "service.dyna_profiles";
pub(crate) const PROVIDES: [&str; 2] = [SERVICE, PROFILES_SERVICE];
pub(crate) const REQUIRES: [&str; 1] = [services::HTTP];
