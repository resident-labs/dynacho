#![forbid(unsafe_code)]

pub mod crypto;
pub mod direct_endpoints;
pub mod discovery;
pub mod files;
mod host;
pub mod manifest;
pub mod models;
pub mod native;
pub mod operations;
mod rate;
pub mod relay;
pub mod sessions;
pub mod settings;
pub mod store;
pub mod tailscale;
pub mod tunnel;
pub mod user_agent;

pub use direct_endpoints::{
    CloudMetadataProbe, InterfaceProvider, NetInterface, SystemCloudMetadataProbe,
    SystemInterfaceProvider,
};
pub use discovery::DiscoveryDeps;
pub use host::{Host, HostError, HostFuture};
pub use manifest::{
    DEFAULT_RELAY, ID, SERVICE, SWEEP_TIMER_ID, TOPIC_ROUTES_UPDATED, TOPIC_SWEEP,
};
pub use models::{
    ApprovalPendingRes, ApproveDeviceReq, AuthCredentials, AuthOutcome, ConnectConfig,
    ConnectError, ConnectSession, ConnectSettings, ExchangeOutcome, ExchangeReq, ExchangeRes,
    HandoffReq, HandoffRes, HelloRes, LinkAttempt, LinkAttemptState, LinkRecord, ListDevicesRes,
    ListSessionsRes, MachineInfo, MintRes, NonceEntry, Owner, PendingApproval, RelayRoute,
    RenewReq, RenewRes, ReportedEndpoint, RevokeDeviceReq, RevokeRes, RevokeSessionReq, RoutesRes,
    SessionSummary, SetSettingsReq, StartLinkReq, StartLinkRes, StatusRes, TrustedDevice,
};
pub use native::DynaConnectNativePlugin;
pub use tunnel::{CloudflaredRunner, TunnelContext, TunnelRunner, TunnelSupervisor};
