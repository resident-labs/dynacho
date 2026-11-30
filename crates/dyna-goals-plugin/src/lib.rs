#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod domain;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod integrations;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod models;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(test)]
mod tests;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{ID, SERVICE};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::{
    CLIENT_ID_LIMIT, DoneGoalReq, GOAL_DETAIL_LIMIT, GOAL_ITEM_TEXT_LIMIT, GOAL_JOURNAL_LIMIT,
    GOAL_LIST_LIMIT, GOAL_TEXT_LIMIT, GoalItem, GoalItemState, GoalJournalEntry, GoalOrigin,
    GoalRecord, GoalState, ItemGoalReq, ItemGoalRes, JournalGoalReq, JournalGoalRes, ListGoalsReq,
    ListGoalsRes, SetGoalReq, SetGoalRes,
};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use api::caller_policy;
#[cfg(feature = "native")]
pub use native::DynaGoalsNativePlugin;
