use serde_json::{Value, json};

use crate::api::dispatch;
use crate::manifest::{GUEST_REQUIRES, REQUIRES, SERVICE};
use crate::tests::mock_host::rig;
use crate::tools::{mounted, unmounted};

#[test]
fn only_native_jobs_require_the_session_log() {
    use nacho_contracts::services::{SESSION, SHELL_LOCAL};

    assert!(REQUIRES.contains(&SESSION));
    assert!(!GUEST_REQUIRES.contains(&SESSION));
    assert!(!REQUIRES.contains(&SHELL_LOCAL));
    assert!(!GUEST_REQUIRES.contains(&SHELL_LOCAL));
}

struct NoShellLocalHost {
    inner: std::sync::Arc<crate::tests::mock_host::MockHost>,
}

impl crate::host::Host for NoShellLocalHost {
    fn gate(&self) -> &crate::host::Gate {
        self.inner.gate()
    }

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> crate::host::HostFuture<'a, Result<Value, crate::host::HostError>> {
        if service == nacho_contracts::services::SHELL_LOCAL {
            return Box::pin(async {
                Err(crate::host::HostError::new(
                    "service_not_found",
                    "service 'service.shell_local' not found",
                ))
            });
        }
        self.inner.call(service, method, input)
    }

    fn job_wait(
        &self,
        event: dyna_session_contracts::JobWait,
    ) -> crate::host::HostFuture<'_, Result<bool, crate::host::HostError>> {
        self.inner.job_wait(event)
    }

    fn sleep(&self, ms: u64) -> crate::host::HostFuture<'_, ()> {
        self.inner.sleep(ms)
    }

    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }
}

#[tokio::test]
async fn local_run_without_shell_local_returns_clear_error() {
    let (state, mock) = rig();
    mock.set_project(Some("/work/demo"));
    let host = NoShellLocalHost { inner: mock };
    let res = dispatch(
        &state,
        &host,
        (SERVICE, "invoke_tool"),
        json!({
            "session_id": "s_no_shell",
            "tool_name": "run_command",
            "arguments": { "command": "echo hi", "description": "test local" }
        }),
    )
    .await
    .unwrap();
    assert_eq!(res["ok"], false);
    assert!(
        res["output"]
            .as_str()
            .unwrap_or_default()
            .contains("service.shell_local is not mounted"),
        "unexpected output: {res}"
    );
}

#[tokio::test]
async fn mount_registers_the_tools_then_hides_the_builtin_shell() {
    let (_, host) = rig();
    mounted(host.as_ref()).await;
    let calls = host.tool_calls();
    let names: Vec<&str> = calls
        .iter()
        .filter(|(method, _)| method == "register_tool")
        .map(|(_, input)| input["def"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["run_command", "job", "code_exec"]);
    assert_eq!(calls[0].1["plugin_id"], "dyna.jobs");
    assert_eq!(calls[0].1["service"], SERVICE);
    let last = calls.last().unwrap();
    assert_eq!(last.0, "set_disabled_builtins");
    assert_eq!(last.1, json!({ "names": ["run_command", "code_exec"] }));
    let description = calls[0].1["def"]["description"].as_str().unwrap();
    assert!(description.contains("30 seconds"));
    assert!(!description.contains("cloud"));
    assert_eq!(
        calls[0].1["def"]["parameters"]["required"],
        json!(["command", "description"])
    );
}

#[tokio::test]
async fn unmount_unregisters_and_gives_the_builtin_shell_back() {
    let (_, host) = rig();
    unmounted(host.as_ref()).await;
    let calls = host.tool_calls();
    assert_eq!(calls[0].0, "unregister_plugin");
    assert_eq!(calls[0].1, json!({ "plugin_id": "dyna.jobs" }));
    assert_eq!(calls[1].0, "set_disabled_builtins");
    assert_eq!(calls[1].1, json!({ "names": [] }));
    let timers = host.timers();
    assert_eq!(timers[0]["method"], "cancel_owner");
}

#[tokio::test]
async fn other_services_and_methods_are_refused() {
    let (state, host) = rig();
    let wrong_service = dispatch(
        &state,
        host.as_ref(),
        ("service.other", "invoke_tool"),
        Value::Null,
    )
    .await;
    assert_eq!(wrong_service.unwrap_err().code, "unknown_service");
    let wrong_method = dispatch(&state, host.as_ref(), (SERVICE, "start"), Value::Null).await;
    assert_eq!(wrong_method.unwrap_err().code, "unknown_method");
}
