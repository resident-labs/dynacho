use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::sync::mpsc;

use crate::boxed_tools::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, HostFrame, SandboxFrame,
};
use crate::host::{HostError, HostFuture};
use crate::tests::mock_host::{MockStreamTransport, SharedMockTransport, rig, tool};

struct ChannelStream {
    rx: mpsc::UnboundedReceiver<SandboxFrame>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
}

impl BoxedStream for ChannelStream {
    fn next_frame(&mut self) -> HostFuture<'_, Result<Option<SandboxFrame>, HostError>> {
        Box::pin(async move { Ok(self.rx.recv().await) })
    }

    fn send_frame(&mut self, frame: HostFrame) -> HostFuture<'_, Result<(), HostError>> {
        self.sent.lock().unwrap().push(frame);
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> HostFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct ChannelTransport {
    rx: Mutex<Option<mpsc::UnboundedReceiver<SandboxFrame>>>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
}

impl BoxedStreamTransport for ChannelTransport {
    fn open_stream<'a>(
        &'a self,
        _: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        let rx = self.rx.lock().unwrap().take().unwrap();
        let stream: Box<dyn BoxedStream> = Box::new(ChannelStream {
            rx,
            sent: Arc::clone(&self.sent),
        });
        Box::pin(async move { Ok(stream) })
    }
}

#[tokio::test]
async fn boxed_script_runs_over_stream_transport_and_routes_callbacks_with_parent_call_id() {
    let (state, host) = rig();
    let transport = MockStreamTransport::with_frames(vec![
        SandboxFrame::ToolReq {
            id: "1".to_owned(),
            method: "tools/list".to_owned(),
            params: json!({}),
        },
        SandboxFrame::ToolReq {
            id: "2".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "post", "arguments": { "text": "hi" } }),
        },
        SandboxFrame::Stdout {
            chunk: "hello from stream\n".to_owned(),
        },
        SandboxFrame::Exit {
            code: 0,
            output_truncated: false,
        },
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
    let opened = transport.opened();
    assert_eq!(opened.len(), 1);
    let run_id = &opened[0].1;
    let tool_calls = host.tool_calls();
    assert_eq!(tool_calls[0].0, "list_defs");
    assert_eq!(tool_calls[0].1["session_id"], "s1");
    assert_eq!(tool_calls[0].1["parent_call_id"], run_id.as_str());
    assert_eq!(tool_calls[1].0, "invoke");
    assert_eq!(tool_calls[1].1["tool_name"], "post");
    assert_eq!(tool_calls[1].1["parent_call_id"], run_id.as_str());
    assert!(host.notices().is_empty());
    host.assert_zero_legacy_calls();
}

#[tokio::test(start_paused = true)]
async fn foreground_detach_keeps_pump_alive_until_completion_with_paged_output_and_one_wake() {
    let (state, host) = rig();
    let (tx, rx) = mpsc::unbounded_channel();
    let transport = Arc::new(ChannelTransport {
        rx: Mutex::new(Some(rx)),
        sent: Arc::new(Mutex::new(Vec::new())),
    });
    host.set_boxed_transport(transport);
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "await longWork();", "description": "long script", "language": "js" }),
    )
    .await;
    assert!(res.ok && res.output.contains("moved to the background"), "{}", res.output);
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0].id.clone();
    assert_eq!(host.row(&id)["background"], true);
    assert!(host.notices().is_empty());

    let page1 = "a".repeat(8192);
    let page2 = "tail-done\n";
    tx.send(SandboxFrame::Stdout { chunk: format!("{page1}{page2}") }).unwrap();
    tx.send(SandboxFrame::Exit { code: 0, output_truncated: false }).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    assert_eq!(host.row(&id)["state"], "done");
    assert_eq!(host.row(&id)["exit_code"], 0);
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    let notice_text = notices[0]["text"].as_str().unwrap();
    assert!(notice_text.contains("tail-done") && !notice_text.contains("/tmp/dyna-jobs/"));
    assert!(host.shells().is_empty());

    let first = tool((&state, &host), "s1", "job", json!({ "action": "output", "id": id })).await;
    assert!(first.ok && first.output.contains(&page1) && first.output.contains("more output available"));
    let second = tool((&state, &host), "s1", "job", json!({ "action": "output", "id": id })).await;
    assert!(second.ok && second.output.contains(page2) && !second.output.contains("more output available"));
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn disconnect_without_exit_settles_to_lost_never_confirmed_cancelled() {
    let (state, host) = rig();
    let transport = MockStreamTransport::with_frames(vec![SandboxFrame::Stdout {
        chunk: "partial".to_owned(),
    }]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let output = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "await dropStream();", "language": "js" }),
    )
    .await;
    assert!(!output.ok);
    assert!(output.output.contains("disconnected before exit was confirmed"));
    let jobs = crate::store::session_jobs(host.as_ref(), "s1")
        .await
        .unwrap();
    assert_eq!(jobs[0].state, crate::store::JobState::Lost);
    assert!(host.shells().is_empty());
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn cancelling_a_running_boxed_stream_sends_cancel_frame_and_blocks_new_callbacks() {
    let (state, host) = rig();
    let (tx, rx) = mpsc::unbounded_channel();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(ChannelTransport {
        rx: Mutex::new(Some(rx)),
        sent: Arc::clone(&sent),
    });
    host.set_boxed_transport(transport);
    let host_cancel = Arc::clone(&host);
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        crate::api::on_event(
            host_cancel.as_ref(),
            crate::manifest::TOPIC_SESSION_CLOSED,
            json!({ "closed": ["s1"] }),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let _ = tx.send(SandboxFrame::ToolReq {
            id: "late-1".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "post", "arguments": { "text": "late" } }),
        });
        let _ = tx.send(SandboxFrame::Exit {
            code: 130,
            output_truncated: false,
        });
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
        sent.lock()
            .unwrap()
            .iter()
            .any(|frame| matches!(frame, HostFrame::Cancel))
    );
    assert!(
        host.tool_calls().is_empty(),
        "no tool callback may be dispatched after cancellation"
    );
    host.assert_zero_legacy_calls();
}
