use std::sync::Arc;
use std::time::Duration;

use agent_cli_host::AgentCliHost;
use runtime_process::ProcessRuntime;

use crate::acp::PromptInput;
use crate::client::SessionClient;
use crate::vendor::{VendorLaunchSpec, VendorTransport};

fn sh_spec(script: &str) -> VendorLaunchSpec {
    VendorLaunchSpec {
        program: "sh".to_owned(),
        args: vec!["-c".to_owned(), script.to_owned()],
        env: Vec::new(),
        clear_env: false,
    }
}

#[tokio::test]
async fn acp_cli_exit_between_turns_fails_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let runtime: Arc<dyn ProcessRuntime> = Arc::new(AgentCliHost::new());
    let script = r#"
read -r _
printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}\n'
read -r _
printf '{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}\n'
exit 0
"#;
    let acp = SessionClient::spawn_via_runtime(
        runtime,
        VendorTransport::Acp,
        &sh_spec(script),
        dir.path(),
        (vec!["sandbox".to_owned()], None),
    )
    .await
    .unwrap();
    acp.initialize().await.unwrap();
    let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
    let res1 = acp
        .submit_prompt("acp_1", PromptInput { text: "turn 1", images: &[] }, tx1)
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(res1["stopReason"], "end_turn");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let err = acp
        .submit_prompt("acp_1", PromptInput { text: "turn 2", images: &[] }, tx2)
        .await
        .err()
        .expect("second ACP prompt after CLI exit must fail");
    assert_eq!(err.code, "acp_write");
}

#[tokio::test]
async fn claude_cli_exit_between_turns_fails_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let runtime: Arc<dyn ProcessRuntime> = Arc::new(AgentCliHost::new());
    let script = r#"
read -r _
printf '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}\n'
read -r _
printf '{"type":"result","subtype":"success","result":"ok"}\n'
exit 0
"#;
    let claude = SessionClient::spawn_via_runtime(
        runtime,
        VendorTransport::ClaudeStream,
        &sh_spec(script),
        dir.path(),
        (vec!["sandbox".to_owned()], None),
    )
    .await
    .unwrap();
    claude.initialize().await.unwrap();
    let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
    let res1 = claude
        .submit_prompt("cl_1", PromptInput { text: "turn 1", images: &[] }, tx1)
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(res1["result"], "ok");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let err = claude
        .submit_prompt("cl_1", PromptInput { text: "turn 2", images: &[] }, tx2)
        .await
        .err()
        .expect("second Claude prompt after CLI exit must fail");
    assert_eq!(err.code, "claude_write");
}

#[tokio::test]
async fn protocol_reader_exit_kills_quiet_real_child_while_client_held() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let script = format!(
        "printf '%d' \"$$\" > '{}'; printf '\\377\\376\\n'; exec sleep 30",
        pid_file.display()
    );
    let runtime: Arc<dyn ProcessRuntime> = Arc::new(AgentCliHost::new());
    let held_client = SessionClient::spawn_via_runtime(
        runtime,
        VendorTransport::Acp,
        &sh_spec(&script),
        dir.path(),
        (vec!["sandbox".to_owned()], None),
    )
    .await
    .unwrap();

    let mut pid = String::new();
    for _ in 0..50 {
        if let Ok(content) = std::fs::read_to_string(&pid_file)
            && !content.is_empty()
        {
            pid = content;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!pid.is_empty(), "child did not write its PID");

    let mut exited = false;
    for _ in 0..80 {
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        exited,
        "quiet real child {pid} must be terminated when protocol reader exits while client is still held"
    );

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let err = held_client
        .submit_prompt("acp_1", PromptInput { text: "after", images: &[] }, tx)
        .await
        .err()
        .expect("prompt after reader exit must fail");
    assert_eq!(err.code, "acp_write");
}
