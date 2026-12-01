#![forbid(unsafe_code)]

mod api;
mod approval;
mod edit;
mod host;
mod link;
mod manifest;
mod models;
mod native;
mod prompt;
mod route;
mod settings;
mod store;
mod tools;

#[cfg(test)]
mod tests;

pub use manifest::{ID, SERVICE};
pub use native::DynaProfilesNativePlugin;
