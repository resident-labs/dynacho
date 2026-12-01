use serde::Deserialize;
use serde_json::Value;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::shell::SLOT_HOME_MAIN;
use crate::view;

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
}

#[derive(Clone, Copy)]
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
        "render_ui" => render_ui(host, decode(input)?).await,
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SERVICE}.{}", meta.method),
        )),
    }
}

async fn render_ui<H: Host + ?Sized>(host: &H, req: RenderSlotReq) -> Result<Value, HostError> {
    if req.slot != SLOT_HOME_MAIN {
        return Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.home",
        ));
    }
    encode(&view::render(host).await?)
}
