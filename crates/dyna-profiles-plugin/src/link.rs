use serde_json::json;

use crate::host::Host;
use crate::manifest::{ID, LINK_SERVICE, SERVICE};

pub(crate) async fn register_allowlist<H: Host + ?Sized>(host: &H) {
    let req = json!({
        "plugin_id": ID,
        "service": SERVICE,
        "methods": ["link_complete", "link_tool", "link_tool_defs"]
    });
    let _ = host.call(LINK_SERVICE, "allow", req).await;
}
