#![forbid(unsafe_code)]

#[cfg(any(feature = "native", test))]
mod api;
#[cfg(any(feature = "native", test))]
mod host;
#[cfg(any(feature = "native", test))]
mod manage;
#[cfg(any(feature = "native", test))]
pub mod manifest;
#[cfg(feature = "native")]
mod native;
#[cfg(any(feature = "native", test))]
mod poll;
#[cfg(any(feature = "native", test))]
mod run;
#[cfg(any(feature = "native", test))]
mod shell;
#[cfg(any(feature = "native", test))]
mod state;
#[cfg(any(feature = "native", test))]
mod store;
#[cfg(any(feature = "native", test))]
mod text;
#[cfg(any(feature = "native", test))]
mod tools;

#[cfg(test)]
mod tests;

#[cfg(feature = "native")]
pub use native::DynaJobsNativePlugin;
