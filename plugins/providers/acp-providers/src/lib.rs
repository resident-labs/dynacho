#![forbid(unsafe_code)]

pub mod accounts;
pub mod acp;
pub mod agy;
pub mod api;
mod attachments;
pub mod claude;
pub mod client;
mod events;
mod external_turn;
pub mod host;
pub mod installer;
pub mod manifest;
mod mcp;
mod native;
mod sandbox;
mod supervisor;
pub mod turn;
mod usage_sync;
pub mod vendor;
pub mod vibe;

#[cfg(test)]
mod tests;

pub use agy::AgyVendor;
pub use claude::ClaudeVendor;
pub use client::SessionClient;
pub use manifest::{ID, RUNTIME_ID, SERVICE};
pub use native::DynaAgentCliNativePlugin;
pub use vendor::{
    AcpVendor, LaunchContext, SignInCompleted, TurnErrorKind, VendorLaunchSpec, VendorTransport,
};
pub use vibe::VibeVendor;
