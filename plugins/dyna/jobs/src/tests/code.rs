use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use crate::host::Host;
use crate::tests::mock_host::{rig, tool};

fn decoded_source(script: &str) -> String {
    let encoded = script
        .split("printf %s ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap()
}

#[tokio::test]
async fn sandbox_codemode_launches_node_with_workspace_helpers_and_backgrounds_as_a_job() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let code = "return run_command('sleep 90; echo done').stdout;";
    let start = host.now_ms();
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": code, "description": "wait for work" }),
    )
    .await;
    assert!(res.ok);
    assert_eq!(host.now_ms() - start, 30_000);
    let id = &host.started()[0];
    assert_eq!(host.row(id)["background"], true);
    assert_eq!(host.row(id)["command"], code);
    let shell = decoded_source(&host.shells()[0]);
    assert!(shell.contains("exec node \"$d/code.cjs\""));
    assert_eq!(decoded_source(&shell), sandbox_codemode::node_source(code));
}

#[tokio::test]
async fn local_codemode_still_uses_the_hosts_bounded_interpreter() {
    let (state, host) = rig();
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "echo ok" }),
    )
    .await;
    assert!(res.ok);
    assert_eq!(res.output, "echo ok");
    assert_eq!(
        res.backend_used.as_deref(),
        Some("bounded-test-interpreter")
    );
    assert!(host.started().is_empty());
}
