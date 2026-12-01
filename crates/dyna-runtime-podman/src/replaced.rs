use serde_json::{Value, json};

use crate::api::BoxRecord;
use crate::client;
use crate::host::{Host, HostError};
use crate::manifest::REPLACED_NACHO_PLUGINS;

pub(crate) async fn disable_in_box<H: Host>(host: &H, record: &BoxRecord) -> Result<(), HostError> {
    for plugin_id in REPLACED_NACHO_PLUGINS {
        let url = client::box_endpoint(
            record.local_port,
            &record.session_id,
            "service/service.kernel_control/disable_plugin",
        );
        let _: Value = client::post_json(
            host,
            &record.token,
            &url,
            &json!({ "plugin_id": plugin_id }),
        )
        .await?;
    }
    Ok(())
}
