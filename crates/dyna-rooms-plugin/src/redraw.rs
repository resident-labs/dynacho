use nacho_contracts::topics;
use serde_json::json;

use crate::host::Host;
use crate::manifest::ID;

pub(crate) async fn emit_ui_updated<H: Host + ?Sized>(host: &H, kind: &str) {
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "kind": kind, "plugin_id": ID }))
        .await;
}
