#![forbid(unsafe_code)]

pub mod manifest;
mod native;
pub mod process;

#[cfg(test)]
mod tests;

pub use manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
pub use native::AgentCliHostNativePlugin;
