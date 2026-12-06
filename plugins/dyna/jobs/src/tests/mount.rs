use serde_json::{Value, json};

use crate::api::dispatch;
use crate::manifest::{REQUIRES, SERVICE};
use crate::tests::mock_host::rig;
use crate::tools::{mounted, unmounted};

#[test]
fn requires_compute_and_never_local_services() {
    use nacho_contracts::services::{CODEMODE, COMPUTE, PROJECTS, RUNTIMES, SESSION, SHELL_LOCAL};

    assert!(REQUIRES.contains(&SESSION));
    assert!(REQUIRES.contains(&COMPUTE));
    assert!(!REQUIRES.contains(&SHELL_LOCAL));
    assert!(!REQUIRES.contains(&CODEMODE));
    assert!(!REQUIRES.contains(&PROJECTS));
    assert!(!REQUIRES.contains(&RUNTIMES));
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
    assert!(description.contains("job tool"));
    assert!(!description.contains("local project"));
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
