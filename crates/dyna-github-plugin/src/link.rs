use serde_json::json;

use crate::host::Host;
use crate::manifest::{ID, LINK_SERVICE, SERVICE};

pub(crate) const ALLOWED_METHODS: [&str; 2] = ["link_tool", "link_tool_defs"];

pub(crate) async fn register_allowlist<H: Host + ?Sized>(host: &H) {
    let req = json!({
        "plugin_id": ID,
        "service": SERVICE,
        "methods": ALLOWED_METHODS
    });
    let _ = host.call(LINK_SERVICE, "allow", req).await;
}
