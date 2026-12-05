#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod accounts;
pub mod acp;
pub mod agy;
pub mod api;
mod attachments;
mod boxed_mcp;
pub mod claude;
pub mod client;
mod events;
mod external_turn;
pub mod host;
pub mod installer;
pub mod manifest;
mod mcp;
mod mcp_launch;
mod native;
mod sandbox;
mod session_binding;
mod supervisor;
mod tool_admission;
mod tool_telemetry;
pub mod turn;
mod usage_sync;
pub mod vendor;
pub mod vibe;

#[cfg(test)]
mod tests;

pub use agy::AgyVendor;
pub use claude::ClaudeVendor;
pub use client::SessionClient;
pub use manifest::{ID, RUNTIME_ID, SERVICE};
pub use native::DynaAgentCliNativePlugin;
pub use vendor::{
    AcpVendor, LaunchContext, SignInCompleted, TurnErrorKind, VendorLaunchSpec, VendorTransport,
};
pub use vibe::VibeVendor;

pub fn is_boxed_mcp_control(service: &str, method: &str) -> bool {
    service == SERVICE
        && matches!(
            method,
            boxed_mcp::TOOL_EXCLUSIONS | boxed_mcp::ISSUE | boxed_mcp::REVOKE
        )
}

#[derive(Debug, Clone, Default)]
pub struct VendorBinaryOverrides {
    pub agy_binary: Option<PathBuf>,
    pub agy_hook_binary: Option<String>,
    pub vibe_binary: Option<PathBuf>,
    pub claude_binary: Option<PathBuf>,
}

pub fn default_vendors(
    data_dir: &Path,
    overrides: &VendorBinaryOverrides,
) -> Vec<Arc<dyn AcpVendor>> {
    let bin_dir = data_dir.join("cli").join("bin");
    let agy_bin = overrides
        .agy_binary
        .clone()
        .unwrap_or_else(|| bin_dir.join("agy"));
    let agy_hook = overrides
        .agy_hook_binary
        .clone()
        .unwrap_or_else(default_agy_hook_binary);
    let vibe_bin = overrides
        .vibe_binary
        .clone()
        .unwrap_or_else(|| bin_dir.join("vibe-acp"));
    let claude_bin = overrides
        .claude_binary
        .clone()
        .unwrap_or_else(|| bin_dir.join("claude"));
    vec![
        Arc::new(AgyVendor::new(agy_bin, agy_hook)),
        Arc::new(VibeVendor::new(vibe_bin)),
        Arc::new(ClaudeVendor::new(claude_bin)),
    ]
}

fn default_agy_hook_binary() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("dyna-agy-hook")))
        .filter(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dyna-agy-hook".to_owned())
}
