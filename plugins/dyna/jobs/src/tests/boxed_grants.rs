use std::sync::Arc;

use serde_json::json;

use crate::boxed_tools::{HostFrame, SandboxFrame};
use crate::tests::mock_host::{MockStreamTransport, SharedMockTransport, rig, tool};

#[tokio::test]
async fn boxed_script_runs_over_stream_transport_and_returns_output() {
    let (state, host) = rig();
    let transport = MockStreamTransport::with_frames(vec![
        SandboxFrame::Stdout {
            chunk: "hello from stream\n".to_owned(),
        },
        SandboxFrame::Exit { code: 0 },
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let output = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 'hello from stream';", "language": "js" }),
    )
    .await;
    assert!(output.ok);
    assert_eq!(output.output, "hello from stream\n");
    assert_eq!(output.backend_used.as_deref(), Some("sandbox"));
    assert_eq!(transport.opened().len(), 1);
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn cancelling_a_running_boxed_stream_sends_cancel_frame() {
    let (state, host) = rig();
    let transport = MockStreamTransport::hanging();
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let host_cancel = Arc::clone(&host);
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        crate::api::on_event(
            host_cancel.as_ref(),
            crate::manifest::TOPIC_SESSION_CLOSED,
            json!({ "closed": ["s1"] }),
        )
        .await;
    });
    let output = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "await new Promise(() => {});", "language": "js" }),
    )
    .await;
    cancel_task.await.unwrap();
    assert!(!output.ok);
    assert!(
        transport
            .sent()
            .iter()
            .any(|frame| matches!(frame, HostFrame::Cancel))
    );
    host.assert_zero_legacy_calls();
}
