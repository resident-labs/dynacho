#![forbid(unsafe_code)]

mod api;
mod approval;
mod edit;
mod host;
mod manifest;
mod models;
mod native;
mod prompt;
mod rollout;
mod route;
mod settings;
mod staged;
mod store;
mod tools;

#[cfg(test)]
mod tests;

pub use manifest::{ID, SERVICE};
pub use native::DynaProfilesNativePlugin;
