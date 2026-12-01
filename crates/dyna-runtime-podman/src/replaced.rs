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
        let response = client::post_response(
            host,
            &record.token,
            &url,
            &json!({ "plugin_id": plugin_id }),
        )
        .await?;
        if response.status == 404 && plugin_absent(&response.body, plugin_id) {
            continue;
        }
        if response.status >= 400 {
            return Err(client::http_status_error(
                &url,
                response.status,
                &response.body,
            ));
        }
    }
    Ok(())
}

fn plugin_absent(body: &str, plugin_id: &str) -> bool {
    let expected = format!("plugin '{plugin_id}' not found");
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|body| body.get("error")?.as_str().map(|error| error == expected))
        .unwrap_or(false)
}
