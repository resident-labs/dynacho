use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use serde_json::json;

use crate::models::ScriptEnd;
use crate::runtime::{
    BoxFuture, CancelFlag, HostBridge, RuntimeError, ScriptCall, ScriptReply, ScriptRequest,
    ScriptRuntime,
};

struct MockBridge;

impl HostBridge for MockBridge {
    fn call(&self, call: ScriptCall) -> BoxFuture<'_, ScriptReply> {
        Box::pin(async move {
            ScriptReply {
                value: Some(json!({"echo": call.op})),
                ..ScriptReply::default()
            }
        })
    }

    fn send(&self, _call: ScriptCall) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct MockRuntime;

impl ScriptRuntime for MockRuntime {
    fn execute<'a>(
        &'a self,
        request: ScriptRequest,
        bridge: Arc<dyn HostBridge>,
        cancel: CancelFlag,
    ) -> BoxFuture<'a, Result<ScriptEnd, RuntimeError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(RuntimeError::Cancelled);
            }
            let reply = bridge
                .call(ScriptCall {
                    op: "agent".to_owned(),
                    parent: request.parent,
                    phase: String::new(),
                    lane: String::new(),
                    scope: String::new(),
                    event: 0,
                    payload: json!(request.script),
                    opts: json!({}),
                })
                .await;
            Ok(ScriptEnd {
                value: reply.value.unwrap_or_default().to_string(),
                failure: None,
                served: false,
            })
        })
    }
}

fn block_on_ready<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut pinned = Box::pin(fut);
    match pinned.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("mock future stayed pending"),
    }
}

#[test]
fn mock_runtime_executes_and_honors_cancel_flag() {
    let rt = MockRuntime;
    let bridge: Arc<dyn HostBridge> = Arc::new(MockBridge);
    let cancel = CancelFlag::new();
    let req = ScriptRequest {
        script: "hello".to_owned(),
        args: "null".to_owned(),
        parent: String::new(),
        depth: 0,
        service_mode: None,
    };
    let end = block_on_ready(rt.execute(req.clone(), Arc::clone(&bridge), cancel.clone()))
        .expect("run");
    assert_eq!(end.value, r#"{"echo":"agent"}"#);

    cancel.cancel();
    assert!(cancel.is_cancelled());
    let err = block_on_ready(rt.execute(req, bridge, cancel)).unwrap_err();
    assert_eq!(err, RuntimeError::Cancelled);
}
