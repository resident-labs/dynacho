pub mod handoff;
mod hooks;
pub mod manifest;
mod pinned;
mod state;

#[cfg(test)]
mod tests;

use std::sync::Mutex;

use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde::Deserialize;

use crate::handoff::{PendingHandoffRes, PrepareHandoffReq, SessionIdReq};
use crate::manifest::{
    ID, PRE_TURN_PRIORITY, PROVIDES, REQUIRES, SERVICE, TOPIC_SESSION_CLOSED, VERSION,
};
use crate::state::PoolState;

pub use crate::manifest::{ID as PLUGIN_ID, SERVICE as SERVICE_NAME};
pub use crate::state::PendingHandoff;

#[derive(Debug, Deserialize)]
struct SessionClosedEvent {
    #[serde(default)]
    closed: Vec<String>,
}

pub struct DynaProviderPoolPlugin {
    state: PoolState,
    ctx: Mutex<Option<Context>>,
}

impl Default for DynaProviderPoolPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl DynaProviderPoolPlugin {
    pub fn new() -> Self {
        Self {
            state: PoolState::default(),
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.provider-pool is not mounted"))
    }

    async fn dispatch(
        &self,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        if service != SERVICE {
            return Err(KernelError::ServiceNotFound(service.to_owned()));
        }
        match method {
            "pending_handoff" => {
                let req: SessionIdReq = input.parse_json()?;
                let pending = self.state.get_handoff(&req.session_id);
                Payload::json(&PendingHandoffRes { pending })
            }
            "prepare_handoff" => {
                let req: PrepareHandoffReq = input.parse_json()?;
                let ctx = self.context()?;
                let res = handoff::prepare_handoff(&self.state, &ctx, req).await?;
                Payload::json(&res)
            }
            "clear_session" => {
                let req: SessionIdReq = input.parse_json()?;
                self.state.clear_session(&req.session_id);
                Ok(Payload::empty())
            }
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unsupported method {SERVICE}.{other}"),
            )),
        }
    }
}

impl PluginInstance for DynaProviderPoolPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.iter().map(|s| (*s).to_owned()).collect(),
            requires: REQUIRES.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE)?;
            ctx.intercept(topics::AGENT_PRE_TURN, PRE_TURN_PRIORITY)?;
            ctx.subscribe(topics::AGENT_DONE)?;
            ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move { self.dispatch(service, method, input).await })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == topics::AGENT_PRE_TURN {
                let ctx = self.context()?;
                let next = hooks::on_pre_turn(&self.state, &ctx, data).await?;
                return Ok(InterceptOutcome::Pass(next));
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic == topics::AGENT_DONE {
                let ctx = self.context()?;
                hooks::on_agent_done(&self.state, &ctx, data).await?;
            } else if topic == TOPIC_SESSION_CLOSED
                && let Ok(event) = data.parse_json::<SessionClosedEvent>()
            {
                for session_id in event.closed {
                    self.state.clear_session(&session_id);
                }
            }
            Ok(())
        })
    }
}
