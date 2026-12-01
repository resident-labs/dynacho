use std::sync::Arc;
use std::time::Duration;

use dyna_workflows_core::prelude::build_script_envelope;
use dyna_workflows_core::{
    BoxFuture, CancelFlag, HostBridge, RuntimeError, ScriptCall, ScriptEnd, ScriptReply,
    ScriptRequest, ScriptRuntime,
};
use rquickjs::prelude::Async;
use rquickjs::{AsyncContext, AsyncRuntime, Ctx, Error as JsError, Function, Promise, async_with};

const MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 1024 * 1024;
const CANCEL_POLL_MS: u64 = 25;

const DYNA_GLOBAL_SETUP: &str = r#"
(() => {
  const forbidden = (name) => () => {
    throw new Error(name + " would differ when the run resumes. Pass the value in args.");
  };
  const NativeDate = Date;
  const GuardedDate = function Date(...values) {
    if (!new.target) forbidden("Date()")();
    if (values.length === 0) forbidden("new Date()")();
    return Reflect.construct(NativeDate, values, new.target);
  };
  GuardedDate.prototype = NativeDate.prototype;
  GuardedDate.parse = NativeDate.parse;
  GuardedDate.UTC = NativeDate.UTC;
  GuardedDate.now = forbidden("Date.now()");
  NativeDate.now = GuardedDate.now;
  Object.defineProperty(NativeDate.prototype, "constructor", {
    value: GuardedDate,
    writable: true,
    configurable: true,
  });
  Object.defineProperty(globalThis, "Date", { value: GuardedDate, writable: true, configurable: true });
  Math.random = forbidden("Math.random()");
})();
globalThis.dyna = Object.freeze({
  call: async (msg) => JSON.parse(await __dyna_call_json(JSON.stringify(msg))),
  send: async (msg) => { await __dyna_send_json(JSON.stringify(msg)); },
});
"#;

#[derive(Debug, Clone, Default)]
pub(crate) struct QuickJsRuntime;

impl QuickJsRuntime {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl ScriptRuntime for QuickJsRuntime {
    fn execute<'a>(
        &'a self,
        request: ScriptRequest,
        bridge: Arc<dyn HostBridge>,
        cancel: CancelFlag,
    ) -> BoxFuture<'a, Result<ScriptEnd, RuntimeError>> {
        Box::pin(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let join = tokio::task::spawn_blocking(move || {
                let res = run_on_local_rt(request, bridge, cancel);
                let _ = tx.send(res);
            });
            let _ = join.await;
            rx.await
                .unwrap_or_else(|_| Err(RuntimeError::Execution("quickjs worker dropped".to_owned())))
        })
    }
}

fn run_on_local_rt(
    request: ScriptRequest,
    bridge: Arc<dyn HostBridge>,
    cancel: CancelFlag,
) -> Result<ScriptEnd, RuntimeError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RuntimeError::Execution(err.to_string()))?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, execute_quickjs(request, bridge, cancel))
}

async fn execute_quickjs(
    request: ScriptRequest,
    bridge: Arc<dyn HostBridge>,
    cancel: CancelFlag,
) -> Result<ScriptEnd, RuntimeError> {
    if cancel.is_cancelled() {
        return Err(RuntimeError::Cancelled);
    }
    let envelope = build_script_envelope(
        &request.script,
        &request.args,
        &request.parent,
        request.depth,
        request.service_mode.as_ref(),
    )
    .map_err(|err| RuntimeError::Execution(err.to_string()))?;
    let rt = AsyncRuntime::new().map_err(|err| RuntimeError::Execution(err.to_string()))?;
    rt.set_memory_limit(MEMORY_LIMIT_BYTES).await;
    rt.set_max_stack_size(MAX_STACK_BYTES).await;
    let interrupt_cancel = cancel.clone();
    rt.set_interrupt_handler(Some(Box::new(move || interrupt_cancel.is_cancelled())))
        .await;
    let ctx = AsyncContext::full(&rt)
        .await
        .map_err(|err| RuntimeError::Execution(err.to_string()))?;
    let raw_out = run_in_context(&ctx, &envelope, bridge, cancel).await?;
    serde_json::from_str::<ScriptEnd>(&raw_out)
        .map_err(|err| RuntimeError::Execution(format!("invalid script end JSON: {err}")))
}

async fn run_in_context(
    ctx: &AsyncContext,
    envelope: &str,
    bridge: Arc<dyn HostBridge>,
    cancel: CancelFlag,
) -> Result<String, RuntimeError> {
    let wrapped = format!(
        "(async () => {{ const __run = async () => {{{envelope}\n}}; return JSON.stringify(await __run()); }})()"
    );
    async_with!(ctx => |js_ctx| {
        install_bridge(&js_ctx, bridge, &cancel)?;
        let promise: Promise = js_ctx
            .eval(wrapped.as_str())
            .map_err(|err| format_js_error(&js_ctx, err, &cancel))?;
        let fut = promise.into_future::<String>();
        tokio::pin!(fut);
        let cancel_fut = wait_until_cancelled(cancel.clone());
        tokio::pin!(cancel_fut);
        let outcome = tokio::select! {
            res = &mut fut => res,
            _ = &mut cancel_fut => return Err(RuntimeError::Cancelled),
        };
        outcome.map_err(|err| format_js_error(&js_ctx, err, &cancel))
    })
    .await
}

fn install_bridge<'js>(
    ctx: &Ctx<'js>,
    bridge: Arc<dyn HostBridge>,
    cancel: &CancelFlag,
) -> Result<(), RuntimeError> {
    let call_bridge = Arc::clone(&bridge);
    let call_fn = Function::new(
        ctx.clone(),
        Async(move |raw: String| {
            let bridge = Arc::clone(&call_bridge);
            async move { handle_call_json(&*bridge, &raw).await }
        }),
    )
    .map_err(|err| format_js_error(ctx, err, cancel))?;
    let send_bridge = Arc::clone(&bridge);
    let send_fn = Function::new(
        ctx.clone(),
        Async(move |raw: String| {
            let bridge = Arc::clone(&send_bridge);
            async move { handle_send_json(&*bridge, &raw).await }
        }),
    )
    .map_err(|err| format_js_error(ctx, err, cancel))?;
    let globals = ctx.globals();
    globals
        .set("__dyna_call_json", call_fn)
        .map_err(|err| format_js_error(ctx, err, cancel))?;
    globals
        .set("__dyna_send_json", send_fn)
        .map_err(|err| format_js_error(ctx, err, cancel))?;
    ctx.eval::<(), _>(DYNA_GLOBAL_SETUP)
        .map_err(|err| format_js_error(ctx, err, cancel))
}

async fn handle_call_json(bridge: &dyn HostBridge, raw: &str) -> rquickjs::Result<String> {
    let reply = match serde_json::from_str::<ScriptCall>(raw) {
        Ok(call) => bridge.call(call).await,
        Err(err) => ScriptReply {
            error: Some(format!("invalid host call payload: {err}")),
            ..Default::default()
        },
    };
    Ok(serde_json::to_string(&reply)
        .unwrap_or_else(|err| format!("{{\"error\":\"{}\"}}", err)))
}

async fn handle_send_json(bridge: &dyn HostBridge, raw: &str) -> rquickjs::Result<()> {
    if let Ok(call) = serde_json::from_str::<ScriptCall>(raw) {
        bridge.send(call).await;
    }
    Ok(())
}

async fn wait_until_cancelled(cancel: CancelFlag) {
    while !cancel.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(CANCEL_POLL_MS)).await;
    }
}

fn format_js_error(ctx: &Ctx<'_>, err: JsError, cancel: &CancelFlag) -> RuntimeError {
    if cancel.is_cancelled() {
        return RuntimeError::Cancelled;
    }
    if !matches!(err, JsError::Exception) {
        let text = err.to_string();
        if text.to_ascii_lowercase().contains("memory") {
            return RuntimeError::MemoryLimit;
        }
        return RuntimeError::Execution(text);
    }
    let caught = ctx.catch();
    let msg = if let Some(exc) = caught.into_exception() {
        let message = exc.message().unwrap_or_else(|| "script exception".to_owned());
        match exc.stack() {
            Some(stack) if !stack.is_empty() => format!("{message}\n{stack}"),
            _ => message,
        }
    } else {
        "script threw an exception".to_owned()
    };
    if msg.to_ascii_lowercase().contains("out of memory") {
        RuntimeError::MemoryLimit
    } else if msg.to_ascii_lowercase().contains("interrupted") && cancel.is_cancelled() {
        RuntimeError::Cancelled
    } else {
        RuntimeError::Execution(msg)
    }
}
