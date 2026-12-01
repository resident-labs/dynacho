#![forbid(unsafe_code)]

pub mod accounts;
pub mod acp;
pub mod agy;
pub mod api;
mod attachments;
mod events;
pub mod host;
pub mod installer;
pub mod manifest;
mod mcp;
mod native;
mod supervisor;
pub mod turn;
pub mod vendor;
pub mod vibe;

#[cfg(test)]
mod tests;

pub use agy::AgyVendor;
pub use manifest::{ID, RUNTIME_ID, SERVICE};
pub use native::DynaAgentCliNativePlugin;
pub use vendor::{AcpVendor, SignInCompleted, TurnErrorKind, VendorLaunchSpec};
pub use vibe::VibeVendor;
