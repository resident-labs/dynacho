#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod checkins;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod checkins_plan;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod models;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(test)]
mod checkins_tests;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, SERVICE, TOPIC_CHECKINS_TICK, TOPIC_TRANSFER, TOPIC_TRANSFERRED};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::{
    CheckinState, CheckinStatusReq, CheckinStatusRes, CheckinTickReq, CheckinTickRes,
    CheckinsConfig, HoldRecord, HoldReq, HoldRes, HolderOfReq, HolderOfRes, ListReq, ListRes,
    ProgressReq, ProgressRes, ReleaseReq, ReleaseRes, TransferHookPayload, TransferReq,
    TransferRes, TransferredEvent,
};
#[cfg(feature = "native")]
pub use native::DynaResponsibilitiesNativePlugin;
