#![forbid(unsafe_code)]

mod api;
mod host;
mod manifest;
mod native;

#[cfg(test)]
mod tests;

pub use manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
pub use native::SessionInboxNativePlugin;
