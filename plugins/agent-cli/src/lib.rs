#![forbid(unsafe_code)]

pub mod accounts;
pub mod acp;
pub mod api;
mod events;
pub mod host;
pub mod manifest;
mod mcp;
mod native;
mod supervisor;
pub mod turn;
pub mod vendor;

#[cfg(test)]
mod tests;

pub use manifest::{ID, RUNTIME_ID, SERVICE};
pub use native::DynaAgentCliNativePlugin;
pub use vendor::{AcpVendor, TurnErrorKind, VendorLaunchSpec};
