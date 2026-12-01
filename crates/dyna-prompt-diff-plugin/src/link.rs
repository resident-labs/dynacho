use serde_json::json;

use crate::host::{Host, HostError};
use crate::manifest::{ID, LINK_SERVICE, SERVICE};

pub(crate) async fn register_allowlist<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let req = json!({
        "plugin_id": ID,
        "service": SERVICE,
        "methods": ["link_pre_model"]
    });
    host.call(LINK_SERVICE, "allow", req).await.map(|_| ())
}
