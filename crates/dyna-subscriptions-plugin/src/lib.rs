#![forbid(unsafe_code)]

mod api;
mod domain;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
mod host;
mod integrations;
mod manifest;
mod models;
#[cfg(feature = "native")]
mod native;
mod store;
mod where_filter;

#[cfg(test)]
mod tests;

pub use api::caller_policy;
pub use manifest::{ID, SERVICE, TOPIC_FIRED, TOPIC_TICK, VERSION};
pub use models::{
    AddRes, DeliverEventRes, EventFields, FireRes, IngestFeedRes, ListRes, RemoveRes,
    SetEnabledRes, StateRes, SubscriptionInfo, SubscriptionScope, TickRes, UpdateRes,
};
#[cfg(feature = "native")]
pub use native::DynaSubscriptionsNativePlugin;
