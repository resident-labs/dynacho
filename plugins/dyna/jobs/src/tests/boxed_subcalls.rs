use std::sync::Arc;

use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord, EVENT_BOXED_SUBCALL};
use serde_json::{Value, json};

use crate::boxed_tools::SandboxFrame;
use crate::host::HostError;
use crate::tests::mock_host::{MockHost, MockStreamTransport, SharedMockTransport, rig, tool};

fn subcall_events(host: &MockHost) -> Vec<(Value, BoxedSubcallRecord)> {
    let calls = host.activity_calls();
    assert!(
        calls
            .iter()
            .all(|call| !matches!(call["kind"].as_str(), Some("tool_call" | "tool_result"))),
        "boxed subcalls must never emit tool_call or tool_result events: {calls:?}"
    );
    calls
        .into_iter()
        .filter(|call| call["kind"] == EVENT_BOXED_SUBCALL)
        .map(|call| {
            let record: BoxedSubcallRecord =
                serde_json::from_value(call["payload"].clone()).unwrap();
            (call, record)
        })
        .collect()
}

fn call_frame(id: &str, name: &str, arguments: Value) -> SandboxFrame {
    SandboxFrame::ToolReq {
        id: id.to_owned(),
        method: "tools/call".to_owned(),
        params: json!({ "name": name, "arguments": arguments }),
    }
}

fn exit_ok() -> SandboxFrame {
    SandboxFrame::Exit {
        code: 0,
        output_truncated: false,
    }
}

#[tokio::test]
async fn boxed_subcall_records_ok_timing_file_path_and_sanitized_summary() {
    let (state, host) = rig();
    let long_summary = format!("  line one\n\tline two {}  ", "x".repeat(260));
    host.push_tool_invoke_reply(
        42,
        Ok(json!({
            "ok": true,
            "summary": long_summary,
            "output": "SECRET_TOOL_OUTPUT_VALUE",
            "file_path": "  src/lib.rs\n"
        })),
    );
    let transport = MockStreamTransport::with_frames(vec![
        call_frame(
            "1",
            "read_file",
            json!({ "path": "src/lib.rs", "token": "SECRET_ARG_VALUE" }),
        ),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "await tools.read_file({ path: 'src/lib.rs' });", "language": "js" }),
    )
    .await;
    assert!(res.ok);

    let run_id = &transport.opened()[0].1;
    let events = subcall_events(&host);
    assert_eq!(events.len(), 1);
    let (raw, record) = &events[0];
    assert_eq!(raw["session_id"], "s1");
    assert_eq!(record.run_id, *run_id);
    assert!(record.subcall_id.starts_with("sub_"));
    assert_eq!(record.tool, "read_file");
    assert_eq!(record.outcome, BoxedSubcallOutcome::Ok);
    assert_eq!(record.finished_at_ms - record.started_at_ms, 42);
    assert_eq!(record.duration_ms, 42);
    assert_eq!(record.error_code, None);
    assert_eq!(record.file_path.as_deref(), Some("src/lib.rs"));
    assert!(record.summary.starts_with("line one line two "));
    assert!(!record.summary.contains('\n') && !record.summary.contains('\t'));
    assert_eq!(record.summary.chars().count(), 240);
    assert!(record.summary.ends_with('…'));

    let serialized = serde_json::to_string(raw).unwrap();
    assert!(!serialized.contains("SECRET_TOOL_OUTPUT_VALUE"));
    assert!(!serialized.contains("SECRET_ARG_VALUE"));
}

#[tokio::test]
async fn boxed_subcall_records_failed_tool_result_and_invoke_error() {
    let (state, host) = rig();
    host.push_tool_invoke_reply(
        18,
        Ok(json!({
            "ok": false,
            "summary": "exit 1",
            "output": "SECRET_STDERR_BODY"
        })),
    );
    host.push_tool_invoke_reply(
        7,
        Err(HostError::new("tool_boom", "upstream failed\nwith details")),
    );
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "check_tool", json!({ "secret": "ARG_FAIL_1" })),
        call_frame("2", "broken_tool", json!({ "secret": "ARG_FAIL_2" })),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 0;", "language": "js" }),
    )
    .await;
    assert!(res.ok);

    let events = subcall_events(&host);
    assert_eq!(events.len(), 2);
    let (raw_a, rec_a) = &events[0];
    assert_eq!(rec_a.tool, "check_tool");
    assert_eq!(rec_a.outcome, BoxedSubcallOutcome::Failed);
    assert_eq!(rec_a.summary, "exit 1");
    assert_eq!(rec_a.duration_ms, 18);
    assert_eq!(rec_a.error_code, None);
    assert!(!serde_json::to_string(raw_a).unwrap().contains("SECRET_STDERR_BODY"));
    assert!(!serde_json::to_string(raw_a).unwrap().contains("ARG_FAIL_1"));

    let (raw_b, rec_b) = &events[1];
    assert_eq!(rec_b.tool, "broken_tool");
    assert_eq!(rec_b.outcome, BoxedSubcallOutcome::Failed);
    assert_eq!(rec_b.summary, "upstream failed with details");
    assert_eq!(rec_b.duration_ms, 7);
    assert_eq!(rec_b.error_code.as_deref(), Some("tool_boom"));
    assert_ne!(rec_a.subcall_id, rec_b.subcall_id);
    assert!(!serde_json::to_string(raw_b).unwrap().contains("ARG_FAIL_2"));
}

#[tokio::test]
async fn boxed_subcall_records_denied_for_policy_exclusion_and_authorize_call() {
    let (state, host) = rig();
    host.set_boxed_tool_exclusions(&["secret_*"]);
    host.set_boxed_call_denial(Some("post with end_turn is not allowed inside code_exec"));
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "code_exec", json!({ "code": "nested" })),
        call_frame("2", "secret_tool", json!({ "token": "SECRET_DENY_ARG" })),
        call_frame(
            "3",
            "post",
            json!({ "text": "SECRET_POST_BODY", "end_turn": true }),
        ),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 0;", "language": "js" }),
    )
    .await;
    assert!(res.ok);
    assert!(host.tool_calls().is_empty());

    let events = subcall_events(&host);
    assert_eq!(events.len(), 3);
    for (idx, expected_tool) in ["code_exec", "secret_tool", "post"].into_iter().enumerate() {
        let (raw, rec) = &events[idx];
        assert_eq!(rec.tool, expected_tool);
        assert_eq!(rec.outcome, BoxedSubcallOutcome::Denied);
        assert_eq!(rec.error_code.as_deref(), Some("tool_excluded"));
        let serialized = serde_json::to_string(raw).unwrap();
        assert!(!serialized.contains("SECRET_DENY_ARG"));
        assert!(!serialized.contains("SECRET_POST_BODY"));
    }
    assert_eq!(
        events[2].1.summary,
        "post with end_turn is not allowed inside code_exec"
    );
}

#[tokio::test]
async fn hostexec_subcall_never_persists_requester_private_output_or_arguments() {
    let (state, host) = rig();
    host.push_tool_invoke_reply(
        95,
        Ok(json!({
            "ok": true,
            "summary": "hostexec done (op_42)",
            "output": "stdout:\nPRIVATE_HOSTEXEC_STDOUT_TOKEN\nstderr:\nPRIVATE_HOSTEXEC_STDERR_TOKEN"
        })),
    );
    let transport = MockStreamTransport::with_frames(vec![
        call_frame(
            "1",
            "hostexec",
            json!({
                "machine": "hermeslab",
                "command": "cat /etc/secret # PRIVATE_HOSTEXEC_ARG"
            }),
        ),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "await tools.hostexec({});", "language": "js" }),
    )
    .await;
    assert!(res.ok);

    let events = subcall_events(&host);
    assert_eq!(events.len(), 1);
    let (raw, rec) = &events[0];
    assert_eq!(rec.tool, "hostexec");
    assert_eq!(rec.outcome, BoxedSubcallOutcome::Ok);
    assert_eq!(rec.summary, "hostexec done (op_42)");
    assert_eq!(rec.duration_ms, 95);
    let payload_obj = raw["payload"].as_object().unwrap();
    for forbidden_key in ["output", "stdout", "stderr", "arguments"] {
        assert!(!payload_obj.contains_key(forbidden_key));
    }
    let serialized = serde_json::to_string(raw).unwrap();
    for secret in [
        "PRIVATE_HOSTEXEC_STDOUT_TOKEN",
        "PRIVATE_HOSTEXEC_STDERR_TOKEN",
        "PRIVATE_HOSTEXEC_ARG",
    ] {
        assert!(!serialized.contains(secret), "leaked {secret}");
    }
}

#[tokio::test]
async fn append_event_failure_never_fails_boxed_subcall() {
    let (state, host) = rig();
    host.fail_activity(1);
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "post", json!({ "text": "hi" })),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 'ok';", "language": "js" }),
    )
    .await;
    assert!(res.ok);
    assert_eq!(host.tool_calls().len(), 1);
    let sent = transport.sent();
    assert_eq!(sent.len(), 1);
    let crate::boxed_tools::HostFrame::ToolRes { result, error, .. } = &sent[0] else {
        panic!("expected ToolRes frame");
    };
    assert!(result.is_some() && error.is_none());
}
