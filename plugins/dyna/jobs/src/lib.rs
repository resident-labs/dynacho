#![forbid(unsafe_code)]

#[cfg(any(feature = "native", test))]
mod activity;
#[cfg(any(feature = "native", test))]
mod api;
#[cfg(any(feature = "native", test))]
pub mod boxed_tools;
#[cfg(any(feature = "native", test))]
mod code;
#[cfg(feature = "native")]
mod declaration;
#[cfg(any(feature = "native", test))]
pub mod host;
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
mod sandbox;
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

#[cfg(any(feature = "native", test))]
pub use boxed_tools::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, HostFrame, SandboxFrame, StreamTerminal,
    ToolFrameError,
};
#[cfg(any(feature = "native", test))]
pub use dyna_session_contracts::{BoxedToolExclusions, BoxedToolExclusionsStatus};
#[cfg(any(feature = "native", test))]
pub use host::{HostError, HostFuture};
#[cfg(feature = "native")]
pub use native::DynaJobsNativePlugin;
