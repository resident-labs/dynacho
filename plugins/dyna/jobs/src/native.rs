use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_session_contracts::{
    CodemodeAdmission, JobWait, PendingBackgroundJobs, TOPIC_CODEMODE_ADMISSION, TOPIC_JOB_WAIT,
    TOPIC_PENDING_BACKGROUND_JOBS, TOPIC_TOOL_DECLARATIONS, ToolDeclarations,
};
use nacho_contracts::topics::AGENT_CANCEL_REQUESTED;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::boxed_tools::{BoxedRuns, BoxedStreamTransport, SubcallSink};
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, TOPIC_POLL, TOPIC_SESSION_CLOSED, VERSION};
use crate::sandbox::PendingEnsures;
use crate::state::JobsState;
use crate::tools;
use crate::{api, declaration};

#[derive(Clone)]
struct Mounted {
    ctx: Context,
    subcall_sink: Arc<SubcallSink>,
}

pub struct DynaJobsNativePlugin {
    mounted: Mutex<Option<Mounted>>,
    state: JobsState,
    gate: Arc<Gate>,
    boxed_runs: Arc<BoxedRuns>,
    pending_ensures: Arc<PendingEnsures>,
    boxed_transport: Option<Arc<dyn BoxedStreamTransport>>,
}

impl DynaJobsNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
            state: JobsState::new(),
            gate: Arc::new(Gate::default()),
            boxed_runs: Arc::new(BoxedRuns::default()),
            pending_ensures: Arc::new(PendingEnsures::default()),
            boxed_transport: None,
        }
    }

    pub fn with_boxed_transport(transport: Arc<dyn BoxedStreamTransport>) -> Self {
        let mut plugin = Self::new();
        plugin.boxed_transport = Some(transport);
        plugin
    }

    fn mounted(&self) -> Result<Mounted, KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.jobs plugin is not mounted"))
    }

    fn host(&self, mounted: Mounted) -> ContextHost {
        ContextHost {
            ctx: mounted.ctx,
            gate: Arc::clone(&self.gate),
            boxed_runs: Arc::clone(&self.boxed_runs),
            pending_ensures: Arc::clone(&self.pending_ensures),
            subcall_sink: mounted.subcall_sink,
            boxed_transport: self.boxed_transport.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn current_subcall_sink(&self) -> Option<Arc<SubcallSink>> {
        self.mounted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|mounted| Arc::clone(&mounted.subcall_sink))
    }
}

impl Drop for DynaJobsNativePlugin {
    fn drop(&mut self) {
        self.pending_ensures.cancel_all();
        if let Some(prev) = self
            .mounted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            prev.subcall_sink.shutdown();
        }
    }
}

impl Default for DynaJobsNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct ContextHost {
    ctx: Context,
    gate: Arc<Gate>,
    boxed_runs: Arc<BoxedRuns>,
    pending_ensures: Arc<PendingEnsures>,
    subcall_sink: Arc<SubcallSink>,
    boxed_transport: Option<Arc<dyn BoxedStreamTransport>>,
}

impl Host for ContextHost {
    fn clone_host(&self) -> Arc<dyn Host> {
        Arc::new(self.clone())
    }

    fn gate(&self) -> &Gate {
        &self.gate
    }

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .await
                .map_err(host_error)?;
            response_json(&response)
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, payload: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&payload).map_err(host_error)?;
            let response = ctx.emit(topic, payload).await.map_err(host_error)?;
            response_json(&response)
        })
    }

    fn job_wait(&self, event: JobWait) -> HostFuture<'_, Result<bool, HostError>> {
        Box::pin(async move {
            let payload = Payload::json(&event).map_err(host_error)?;
            let response = self
                .ctx
                .emit(TOPIC_JOB_WAIT, payload)
                .await
                .map_err(host_error)?;
            if response.body.is_empty() {
                return Ok(false);
            }
            let wait: JobWait = response.parse_json().map_err(host_error)?;
            Ok(wait.waiting)
        })
    }

    fn boxed_transport(&self) -> Option<Arc<dyn BoxedStreamTransport>> {
        self.boxed_transport.clone()
    }

    fn boxed_runs(&self) -> &BoxedRuns {
        &self.boxed_runs
    }

    fn pending_ensures(&self) -> &PendingEnsures {
        &self.pending_ensures
    }

    fn subcall_sink(&self) -> &SubcallSink {
        &self.subcall_sink
    }

    fn sleep(&self, ms: u64) -> HostFuture<'_, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }
}

impl PluginInstance for DynaJobsNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.subscribe(TOPIC_POLL)?;
            let _ = ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            let _ = ctx.subscribe(AGENT_CANCEL_REQUESTED)?;
            let _ = ctx.intercept(TOPIC_TOOL_DECLARATIONS, 0)?;
            let _ = ctx.intercept(TOPIC_CODEMODE_ADMISSION, 0)?;
            let _ = ctx.intercept(TOPIC_PENDING_BACKGROUND_JOBS, 0)?;
            let mounted = Mounted {
                ctx,
                subcall_sink: Arc::new(SubcallSink::default()),
            };
            let host = self.host(mounted.clone());
            let prev = self
                .mounted
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .replace(mounted);
            if let Some(prev) = prev {
                prev.subcall_sink.shutdown();
            }
            tools::mounted(&host).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.pending_ensures.cancel_all();
            let prev = self
                .mounted
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(prev) = prev {
                prev.subcall_sink.shutdown();
                tools::unmounted(&self.host(prev)).await;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let host = self.host(self.mounted()?);
            let value = request_json(&input)?;
            let output = api::dispatch(&self.state, &host, (service, method), value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let Ok(mounted) = self.mounted() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let host = self.host(mounted);
            match topic {
                TOPIC_CODEMODE_ADMISSION if crate::boxed_tools::available(&host) => {
                    let mut payload: CodemodeAdmission = data.parse_json()?;
                    if crate::sandbox::has_boxed_capabilities(&host, &payload.session_id)
                        .await
                        .unwrap_or(false)
                    {
                        payload.direct_tool = Some(crate::code::CODE_EXEC.to_owned());
                        Ok(InterceptOutcome::Pass(Payload::json(&payload)?))
                    } else {
                        Ok(InterceptOutcome::Pass(data))
                    }
                }
                TOPIC_PENDING_BACKGROUND_JOBS => {
                    let mut payload: PendingBackgroundJobs = data.parse_json()?;
                    let count = crate::store::pending_background_count(&host, &payload.session_id)
                        .await
                        .map_err(kernel_error)?;
                    payload.count = u32::try_from(count).unwrap_or(u32::MAX);
                    Ok(InterceptOutcome::Pass(Payload::json(&payload)?))
                }
                TOPIC_TOOL_DECLARATIONS => {
                    let mut payload: ToolDeclarations = data.parse_json()?;
                    if declaration::contribute(&host, &mut payload).await {
                        Ok(InterceptOutcome::Pass(Payload::json(&payload)?))
                    } else {
                        Ok(InterceptOutcome::Pass(data))
                    }
                }
                _ => Ok(InterceptOutcome::Pass(data)),
            }
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let Ok(mounted) = self.mounted() else {
                return Ok(());
            };
            let value = request_json(&data).unwrap_or(Value::Null);
            api::on_event(&self.host(mounted), topic, value).await;
            Ok(())
        })
    }
}

fn request_json(payload: &Payload) -> Result<Value, KernelError> {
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

fn host_error(error: KernelError) -> HostError {
    match error {
        KernelError::ServiceNotFound(svc) => {
            HostError::new("service_not_found", format!("service '{svc}' not found"))
        }
        KernelError::Plugin { code, message } => HostError::new(code, message),
        other => HostError::new("kernel", other.to_string()),
    }
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
