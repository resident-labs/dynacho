#![forbid(unsafe_code)]

#[cfg(any(feature = "native", test))]
pub mod api;
#[cfg(any(feature = "native", test))]
mod host;
#[cfg(any(feature = "native", test))]
mod integrations;
#[cfg(any(feature = "native", test))]
mod link;
#[cfg(any(feature = "native", test))]
pub mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(feature = "native", test))]
mod open_gate;
#[cfg(any(feature = "native", test))]
mod ops;
#[cfg(any(feature = "native", test))]
mod ops_open;
#[cfg(any(feature = "native", test))]
mod store;
#[cfg(any(feature = "native", test))]
mod tools;
#[cfg(any(feature = "native", test))]
mod transport;

#[cfg(test)]
mod tests;

#[cfg(any(feature = "native", test))]
#[cfg(feature = "native")]
pub use native::DynaGithubNativePlugin;
