use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::shell::SLOT_HOME_MAIN;
use crate::store;
use crate::view;

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
}

#[derive(Debug, Deserialize)]
struct SetNoticeReq {
    text: String,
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
        "ui_action" => encode(&handle_ui_action(host, decode(input)?).await?),
        "set_notice" => set_notice(host, decode(input)?).await,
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

async fn handle_ui_action<H: Host + ?Sized>(
    host: &H,
    req: UiActionReq,
) -> Result<UiActionRes, HostError> {
    match req.action_id.as_str() {
        view::ACTION_DISMISS_NOTICE => {
            store::set_notice(host, "").await?;
            emit_notice_updated(host).await;
            Ok(UiActionRes {
                ok: true,
                message: None,
                data: Value::Null,
            })
        }
        action_id => Ok(UiActionRes {
            ok: false,
            message: Some(format!("unknown action '{action_id}'")),
            data: Value::Null,
        }),
    }
}

async fn set_notice<H: Host + ?Sized>(host: &H, req: SetNoticeReq) -> Result<Value, HostError> {
    if store::notice(host).await? == req.text {
        return Ok(json!({ "ok": true }));
    }
    store::set_notice(host, &req.text).await?;
    emit_notice_updated(host).await;
    Ok(json!({ "ok": true }))
}

async fn emit_notice_updated<H: Host + ?Sized>(host: &H) {
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "notice", "plugin_id": ID }),
        )
        .await;
}
