#![forbid(unsafe_code)]

pub mod admission;
pub mod github;
pub mod nodes;
pub mod pool;
mod pool_build;
pub mod traits;
pub mod types;
pub mod workflow;

#[cfg(test)]
mod tests;

pub use admission::{
    ReservationLoad, admit, admit_runner, admit_service, disk_floor, disk_low, holds_compute,
    reservations, runner_hosts, unmeasured_disk,
};
pub use github::{GitHubClient, GitHubError, HttpRequest, HttpResponse, HttpTransport};
pub use pool::Pool;
pub use traits::{
    BoxFuture, CiError, CiStore, Clock, GitHubApi, HostDriver, HostProvider, HostTelemetry,
    LayerProvider, MessageSession, ScaleCallback, ScaleSetBackend, ScalesetAdapter, ScalesetClient,
    SystemClock, close_message_session,
};
pub use types::{
    BoxRecord, BoxSize, BoxSizeName, BoxState, CiRepo, EgressState, GIB, HostHealth, HostHeldError,
    HostInfo, HostState, LEASE_VARIABLE, LifecycleBox, NAME_PREFIX, PendingReason, Placement,
    PoolNode, RUNNER_IMAGE, RUNNER_SLOTS, Registration, Runner, RunnerImageProblem, RunnerLayer,
    RunnerSpec, SIZES, ScaleSetKey, ServiceHold, ServicePendingReason, ServiceRecord, ServiceState,
    box_size, disk_request, set_name,
};
pub use workflow::{should_use_self_hosted, validate_workflow_gate};
