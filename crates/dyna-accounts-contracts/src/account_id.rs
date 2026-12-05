use std::fmt;

use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservedAccountId;

impl ReservedAccountId {
    pub const CODE: &str = "reserved_account_id";
}

impl fmt::Display for ReservedAccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Account ID '{DEFAULT_ACCOUNT_ID}' is reserved.")
    }
}

impl std::error::Error for ReservedAccountId {}

pub fn validate_account_write_id(id: &str) -> Result<(), ReservedAccountId> {
    if id.trim() == DEFAULT_ACCOUNT_ID {
        return Err(ReservedAccountId);
    }
    Ok(())
}
