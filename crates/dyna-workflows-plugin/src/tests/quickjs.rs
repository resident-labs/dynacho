use std::sync::{Arc, Mutex};

use dyna_workflows_core::{
    BoxFuture, CancelFlag, HostBridge, RuntimeError, ScriptCall, ScriptReply, ScriptRequest,
    ScriptRuntime,
};
use serde_json::{Value, json};

use crate::quickjs::QuickJsRuntime;

#[derive(Default)]
struct RecordingBridge {
    calls: Mutex<Vec<ScriptCall>>,
    sends: Mutex<Vec<ScriptCall>>,
}

impl HostBridge for RecordingBridge {
    fn call(&self, call: ScriptCall) -> BoxFuture<'_, ScriptReply> {
        let op = call.op.clone();
        let payload = call.payload.clone();
        self.calls.lock().unwrap().push(call);
        Box::pin(async move {
            match op.as_str() {
                "agent" => ScriptReply {
                    value: Some(Value::String(format!("ans:{payload}"))),
                    ..Default::default()
                },
                "run" => ScriptReply {
                    value: Some(json!({ "exitCode": 0, "stdout": "ran" })),
                    ..Default::default()
                },
                "post" => ScriptReply {
                    value: Some(Value::Null),
                    ..Default::default()
                },
                _ => ScriptReply {
                    error: Some(format!("unexpected op {op}")),
                    ..Default::default()
                },
            }
        })
    }

    fn send(&self, call: ScriptCall) -> BoxFuture<'_, ()> {
        self.sends.lock().unwrap().push(call);
        Box::pin(async {})
    }
}

#[tokio::test]
async fn quickjs_runs_args_agent_run_parallel_pipeline_post_and_status() {
    let runtime = QuickJsRuntime::new();
    let bridge = Arc::new(RecordingBridge::default());
    let script = r#"
export const meta = { name: "demo", profiles: ["neon"] };
phase("work");
status("starting demo");
log("args", args);
const parts = await parallel([
  () => agent("a"),
  () => run("echo hi"),
]);
const piped = await pipeline([1, 2], async (x) => x * 10);
await post("parent", "done");
return { got: args.x, parts, piped };
"#;
    let req = ScriptRequest {
        script: script.to_owned(),
        args: r#"{"x":7}"#.to_owned(),
        parent: String::new(),
        depth: 0,
        service_mode: None,
    };
    let end = runtime
        .execute(req, Arc::clone(&bridge) as Arc<dyn HostBridge>, CancelFlag::new())
        .await
        .unwrap();
    assert!(end.failure.is_none(), "unexpected failure: {:?}", end.failure);
    let parsed: Value = serde_json::from_str(&end.value).unwrap();
    assert_eq!(parsed["got"], 7);
    assert_eq!(parsed["piped"], json!([10, 20]));
    assert_eq!(bridge.calls.lock().unwrap().len(), 3);
    let sends = bridge.sends.lock().unwrap();
    assert!(sends.iter().any(|c| c.op == "status"));
    assert!(sends.iter().any(|c| c.op == "log"));
}

#[tokio::test]
async fn quickjs_traps_date_now_new_date_and_math_random() {
    let runtime = QuickJsRuntime::new();
    let bridge: Arc<dyn HostBridge> = Arc::new(RecordingBridge::default());
    for expr in ["Date.now()", "new Date()", "Math.random()"] {
        let req = ScriptRequest {
            script: format!("export const meta = {{ name: 't', profiles: ['p'] }}; return {expr};"),
            args: "null".to_owned(),
            parent: String::new(),
            depth: 0,
            service_mode: None,
        };
        let end = runtime
            .execute(req, Arc::clone(&bridge), CancelFlag::new())
            .await
            .unwrap();
        let fail = end.failure.expect("determinism guard must fail script");
        assert!(
            fail.reason.contains("would differ when the run resumes"),
            "unexpected reason for {expr}: {}",
            fail.reason
        );
    }
}

#[tokio::test]
async fn quickjs_rejects_nested_workflow_at_depth_one() {
    let runtime = QuickJsRuntime::new();
    let bridge: Arc<dyn HostBridge> = Arc::new(RecordingBridge::default());
    let req = ScriptRequest {
        script: "export const meta = { name: 'c', profiles: ['p'] }; return await workflow('x', {});"
            .to_owned(),
        args: "null".to_owned(),
        parent: "p1".to_owned(),
        depth: 1,
        service_mode: None,
    };
    let end = runtime.execute(req, bridge, CancelFlag::new()).await.unwrap();
    let fail = end.failure.expect("depth 1 workflow() must fail");
    assert!(fail.reason.contains("nests one level"));
}

#[tokio::test]
async fn quickjs_cancel_interrupts_infinite_loop() {
    let runtime = QuickJsRuntime::new();
    let bridge: Arc<dyn HostBridge> = Arc::new(RecordingBridge::default());
    let cancel = CancelFlag::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        trigger.cancel();
    });
    let req = ScriptRequest {
        script: "export const meta = { name: 'spin', profiles: ['p'] }; while (true) {}".to_owned(),
        args: "null".to_owned(),
        parent: String::new(),
        depth: 0,
        service_mode: None,
    };
    let res = runtime.execute(req, bridge, cancel).await;
    assert_eq!(res, Err(RuntimeError::Cancelled));
}
