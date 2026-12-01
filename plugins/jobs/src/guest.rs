use std::time::Duration;

use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, block_on};
use crate::manifest::{
    GUEST_REQUIRES, ID, LINK_CLIENT_SERVICE, PROVIDES, ROOMS_SERVICE, SERVICE, TOPIC_POLL, VERSION,
};
use crate::state::JobsState;
use crate::tools;

struct WasmHost<'a> {
    ctx: PluginCtx,
    gate: &'a Gate,
}

impl Host for WasmHost<'_> {
    fn gate(&self) -> &Gate {
        self.gate
    }

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            if service == ROOMS_SERVICE {
                call_rooms(ctx, method, &input)
            } else {
                call_ctx(ctx, service, method, &input)
            }
        })
    }

    fn sleep(&self, ms: u64) -> HostFuture<'_, ()> {
        Box::pin(async move {
            std::thread::sleep(Duration::from_millis(ms));
        })
    }

    fn is_guest(&self) -> bool {
        true
    }
}

#[derive(Default)]
struct DynaJobsGuest {
    state: JobsState,
    gate: Gate,
}

impl DynaJobsGuest {
    fn host(&self, ctx: PluginCtx) -> WasmHost<'_> {
        WasmHost {
            ctx,
            gate: &self.gate,
        }
    }
}

impl NachoPlugin for DynaJobsGuest {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: GUEST_REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        let _ = ctx.provide_service(SERVICE)?;
        let _ = ctx.subscribe(TOPIC_POLL)?;
        block_on(tools::mounted(&self.host(ctx)));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        block_on(tools::unmounted(&self.host(ctx)));
        Ok(())
    }

    fn invoke_service(
        &self,
        ctx: PluginCtx,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        let value = request_json(&input)?;
        let host = self.host(ctx);
        let output = block_on(api::dispatch(&self.state, &host, (service, method), value))
            .map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, data: Payload) -> Result<(), PluginError> {
        let value = request_json(&data).unwrap_or(Value::Null);
        block_on(api::on_event(&self.host(ctx), topic, value));
        Ok(())
    }
}

fn call_ctx(
    ctx: PluginCtx,
    service: &str,
    method: &str,
    input: &Value,
) -> Result<Value, HostError> {
    let payload = Payload::json(input).map_err(host_error)?;
    let response = ctx
        .call_service(service, method, payload)
        .map_err(host_error)?;
    response_json(&response)
}

fn call_rooms(ctx: PluginCtx, method: &str, input: &Value) -> Result<Value, HostError> {
    match method {
        "get_session_room" => Ok(json!({ "room_id": "" })),
        "interrupt_pending" => {
            let body = json!({
                "service": ROOMS_SERVICE,
                "method": "link_interrupt",
                "payload": {},
            });
            call_ctx(ctx, LINK_CLIENT_SERVICE, "call", &body)
        }
        "post_notice" => {
            let body = json!({
                "service": ROOMS_SERVICE,
                "method": "link_wake",
                "payload": {
                    "job_id": input["job_id"],
                    "text": input["text"],
                },
            });
            call_ctx(ctx, LINK_CLIENT_SERVICE, "call", &body)
        }
        other => Err(HostError::new(
            "unsupported",
            format!("unsupported rooms method '{other}'"),
        )),
    }
}

fn request_json(payload: &Payload) -> Result<Value, PluginError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json()
}

fn response_json(payload: &Payload) -> Result<Value, HostError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json().map_err(host_error)
}

fn host_error(error: PluginError) -> HostError {
    HostError::new(error.code, error.message)
}

fn plugin_error(error: HostError) -> PluginError {
    PluginError::new(error.code, error.message)
}

nacho_sdk::export_plugin!(DynaJobsGuest);
