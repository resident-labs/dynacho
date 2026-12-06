#![forbid(unsafe_code)]

pub mod manifest;
mod native;
mod probe_parse;
mod settings;
pub mod ssh;
mod store;
mod validate;

#[cfg(test)]
mod tests;

pub use manifest::{ID, SERVICE};
pub use native::DynaMachinesNativePlugin;
pub use ssh::SshBinaries;
