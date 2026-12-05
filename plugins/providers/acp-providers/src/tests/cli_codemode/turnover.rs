use sha2::{Digest, Sha256};

use super::*;
use crate::boxed_mcp::{ISSUE, RunKey};

const BOXED_SECRET: &str = "0123456789abcdef000000000000000000000000000000000000000000000000";

async fn issue_run(state: &AgentCliState, host: &FakeHost, id: &str, saved: &[String]) {
    let excluded: Vec<_> = ["code_exec", "run_command"]
        .into_iter()
        .chain(saved.iter().map(String::as_str))
        .collect();
    dispatch(state, host, ISSUE, json!({
        "session_id": SID, "run_id":id, "ttl_ms":100_000,
        "bearer_sha256":format!("{:x}", Sha256::digest(BOXED_SECRET)), "excluded_tools": excluded
    })).await.unwrap();
}

#[tokio::test]
async fn resets_retire_each_cli_bearer_without_changing_existing_or_saved_boxed_policy() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog {
        native_session_ids: Mutex::new(
            ["original", "narrow", "ordinary"].map(str::to_owned).into(),
        ),
        ..Default::default()
    });
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    *host.mcp_exclusions.lock().unwrap() = vec!["post".into()];
    selection(&host, None);
    run(&state, &host, 1).await.unwrap();
    let old = descriptor(&log, 0);
    let saved = state.mcp_registry.boxed_tool_exclusions(SID);
    issue_run(&state, &host, "existing", &saved).await;
    assert_eq!(state.supervisor.reap_idle(Duration::ZERO).await, [SID]);
    reset(&state, &host).await.unwrap();
    assert_eq!(rpc(&old, "ping", Value::Null).await.0, 401);
    host.mcp_exclusions.lock().unwrap().clear();
    selection(&host, Some("code_exec"));
    run(&state, &host, 2).await.unwrap();
    run(&state, &host, 3).await.unwrap();
    let narrow = descriptor(&log, 1);
    assert_eq!(rpc(&narrow, "ping", Value::Null).await.0, 200);
    issue_run(&state, &host, "delayed", &saved).await;
    reset(&state, &host).await.unwrap();
    selection(&host, None);
    run(&state, &host, 4).await.unwrap();
    assert_eq!(rpc(&narrow, "ping", Value::Null).await.0, 401);
    let prompts = log.params_for("session/prompt");
    for (index, native) in ["original", "narrow", "narrow", "ordinary"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(prompts[index]["sessionId"], native);
        assert_eq!(
            prompts[index]["prompt"][0]["text"],
            format!("request {}", index + 1)
        );
    }
    assert_eq!(prompts.len(), 4);
    for id in ["existing", "delayed"] {
        let key = RunKey {
            session_id: SID.into(),
            run_id: id.into(),
        };
        assert_eq!(
            state
                .mcp_registry
                .boxed
                .authorize(&key, BOXED_SECRET)
                .unwrap(),
            ["code_exec", "run_command", "post"]
        );
    }
}
