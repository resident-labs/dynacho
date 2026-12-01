use serde_json::Value;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::ui;

pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    match meta.method {
        "render_ui" => encode(&ui::render_ui(host, decode(input)?).await?),
        "ui_action" => encode(&ui::handle_action(host, decode(input)?).await),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}
