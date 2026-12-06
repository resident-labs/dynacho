use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use crate::boxed_tools::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, HostFrame, SandboxFrame,
};
use crate::host::{HostError, HostFuture};
use crate::tests::mock_host::{MockStreamTransport, SharedMockTransport, rig, tool};

#[cfg(feature = "native")]
mod declaration;

struct UnavailableTransport;

impl BoxedStreamTransport for UnavailableTransport {
    fn available(&self) -> bool {
        false
    }

    fn open_stream<'a>(
        &'a self,
        _: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        Box::pin(async { panic!("unavailable transport must not be opened") })
    }
}

struct FailingOpenTransport {
    code: &'static str,
    message: &'static str,
}

impl BoxedStreamTransport for FailingOpenTransport {
    fn open_stream<'a>(
        &'a self,
        _: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        let err = HostError::new(self.code, self.message);
        Box::pin(async move { Err(err) })
    }
}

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
async fn js_code_exec_fails_closed_when_boxed_transport_is_missing_or_unavailable() {
    for install_unavailable in [false, true] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        if install_unavailable {
            host.set_boxed_transport(Arc::new(UnavailableTransport));
        }
        let res = tool(
            (&state, &host),
            "s1",
            "code_exec",
            json!({ "code": "return 1;", "description": "no transport", "language": "js" }),
        )
        .await;
        assert!(!res.ok, "install_unavailable={install_unavailable}");
        assert_eq!(res.summary, "error [boxed_tools_unavailable]");
        assert!(host.shells().is_empty(), "JS must never downgrade to Workspace");
        assert!(host.started().is_empty());
        assert!(
            crate::store::session_jobs(host.as_ref(), "s1")
                .await
                .unwrap()
                .is_empty()
        );
        host.assert_zero_legacy_calls();
    }
}

#[tokio::test]
async fn stale_generation_on_open_stream_fails_closed_without_workspace_downgrade() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_transport(Arc::new(FailingOpenTransport {
        code: "stale_generation",
        message: "sandbox generation mismatch",
    }));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 1;", "description": "stale gen", "language": "js" }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.output.contains("sandbox generation mismatch"), "{}", res.output);
    assert!(host.shells().is_empty(), "JS must never downgrade to Workspace");
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn boxed_stream_enforces_snapshotted_exclusions_and_blocks_recursive_tools() {
    let (state, host) = rig();
    host.set_boxed_tool_exclusions(&["post", "github_*"]);
    let transport = MockStreamTransport::with_frames(vec![
        SandboxFrame::ToolReq {
            id: "1".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "code_exec", "arguments": {} }),
        },
        SandboxFrame::ToolReq {
            id: "2".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "run_command", "arguments": {} }),
        },
        SandboxFrame::ToolReq {
            id: "3".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "post", "arguments": {} }),
        },
        SandboxFrame::ToolReq {
            id: "4".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "github_pr", "arguments": {} }),
        },
        SandboxFrame::Stdout {
            chunk: "checked\n".to_owned(),
        },
        SandboxFrame::Exit {
            code: 0,
            output_truncated: false,
        },
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let code = "return 'checked';";
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": code, "description": "check exclusions" }),
    )
    .await;
    assert!(res.ok);
    assert_eq!(res.output, "checked\n");
    let opened = transport.opened();
    assert_eq!(opened.len(), 1);
    assert_eq!(res.backend_used.as_deref(), Some("sandbox"));
    assert_eq!(res.run_id.as_deref(), Some(opened[0].1.as_str()));
    assert_eq!(opened[0].2, sandbox_codemode::node_source_with_tools(code));
    let sent = transport.sent();
    assert_eq!(sent.len(), 4);
    for (idx, expected_id) in ["1", "2", "3", "4"].into_iter().enumerate() {
        match &sent[idx] {
            HostFrame::ToolRes { id, result, error } => {
                assert_eq!(id, expected_id);
                assert!(result.is_none());
                assert_eq!(error.as_ref().unwrap().code, "tool_excluded");
            }
            other => panic!("expected ToolRes, got {other:?}"),
        }
    }
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn isolate_tier_never_runs_boxed_tools() {
    let (state, host) = rig();
    host.set_isolate_only("cf-isolate");
    let transport = MockStreamTransport::with_frames(vec![SandboxFrame::Exit {
        code: 0,
        output_truncated: false,
    }]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let error = crate::code::invoke(&state, host.as_ref(), "s1", json!({ "code": "return 1" }))
        .await
        .unwrap_err();
    assert_eq!(error.code, "boxed_tools_need_box");
    assert!(transport.opened().is_empty());
    assert!(host.shells().is_empty());
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn isolate_and_local_wasm_backend_hints_are_refused() {
    for backend in ["isolate", "local_wasm"] {
        let (state, host) = rig();
        let error = crate::code::invoke(
            &state,
            host.as_ref(),
            "s1",
            json!({ "code": "return 1", "backend": backend }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "sandbox_jobs_unavailable");
        assert!(host.started().is_empty());
        host.assert_zero_legacy_calls();
    }
}

#[tokio::test]
async fn sandbox_invocation_accepts_explicit_languages_and_legacy_aliases() {
    for (language, code) in [
        ("js", "return 1;"),
        ("javascript", "return 1;"),
        ("sh", "echo ok"),
        ("shell", "echo ok"),
        ("bash", "echo ok"),
    ] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        if matches!(language, "js" | "javascript") {
            let transport = MockStreamTransport::with_frames(vec![
                SandboxFrame::Stdout {
                    chunk: "ok\n".to_owned(),
                },
                SandboxFrame::Exit {
                    code: 0,
                    output_truncated: false,
                },
            ]);
            host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
            let res = tool(
                (&state, &host),
                "s1",
                "code_exec",
                json!({"code": code, "language": language}),
            )
            .await;
            assert!(res.ok, "{language}: {}", res.output);
            assert!(host.shells().is_empty());
            let opened = transport.opened();
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].2, sandbox_codemode::node_source_with_tools(code));
        } else {
            host.finish_on_start(0, "ok");
            let res = tool(
                (&state, &host),
                "s1",
                "code_exec",
                json!({"code": code, "language": language}),
            )
            .await;
            assert!(res.ok, "{language}: {}", res.output);
            let script = decoded_source(&host.shells()[0]);
            assert_eq!(script, code);
        }
    }
}

#[tokio::test]
async fn unbound_and_local_codemode_fail_closed_with_zero_legacy_calls() {
    for binding in [None, Some(""), Some("local")] {
        let (state, host) = rig();
        match binding {
            None => host.clear_sandbox(),
            Some(id) => host.set_sandbox(id),
        }
        let transport = MockStreamTransport::with_frames(vec![SandboxFrame::Exit {
            code: 0,
            output_truncated: false,
        }]);
        host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
        let res = tool(
            (&state, &host),
            "s1",
            "code_exec",
            json!({ "code": "return 1;" }),
        )
        .await;
        assert!(!res.ok, "binding={binding:?}");
        assert_eq!(res.summary, "error [compute_unavailable]");
        assert!(res.backend_used.is_none());
        assert!(transport.opened().is_empty());
        assert!(host.started().is_empty());
        assert!(host.shells().is_empty());
        let jobs = crate::store::session_jobs(host.as_ref(), "s1")
            .await
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, crate::store::JobState::Failed);
        assert_eq!(jobs[0].cause.as_deref(), Some("launch"));
        assert!(jobs[0].dir.is_none());
        host.assert_zero_legacy_calls();
    }
}
