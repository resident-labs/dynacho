use crate::contract::{SERVICE_ATTACHMENTS, SERVICE_FILE_STORE};

pub const ID: &str = "dyna.attachments";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = SERVICE_ATTACHMENTS;
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 1] = [SERVICE_FILE_STORE];
