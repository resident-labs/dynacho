use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::boxed_tools::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, HostFrame, SandboxFrame,
};
use crate::host::{HostError, HostFuture};
use crate::tests::mock_host::{MockStreamTransport, SharedMockTransport, rig, tool};

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
const JPEG_1X1_B64: &str = "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==";

fn return_image_frame(id: &str, mime: &str, data_base64: &str, name: &str) -> SandboxFrame {
    SandboxFrame::ToolReq {
        id: id.to_owned(),
        method: "images/return".to_owned(),
        params: json!({
            "mime_type": mime,
            "data_base64": data_base64,
            "name": name,
        }),
    }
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

fn png_of_len(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    STANDARD.encode(bytes)
}

struct ChannelStream {
    rx: mpsc::UnboundedReceiver<SandboxFrame>,
    sent_tx: mpsc::UnboundedSender<HostFrame>,
}

impl BoxedStream for ChannelStream {
    fn next_frame(&mut self) -> HostFuture<'_, Result<Option<SandboxFrame>, HostError>> {
        Box::pin(async move { Ok(self.rx.recv().await) })
    }

    fn send_frame(&mut self, frame: HostFrame) -> HostFuture<'_, Result<(), HostError>> {
        let _ = self.sent_tx.send(frame);
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> HostFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct ChannelTransport {
    stream: Mutex<Option<ChannelStream>>,
    opened_run_id: Mutex<Option<String>>,
}

impl ChannelTransport {
    fn new(stream: ChannelStream) -> Arc<Self> {
        Arc::new(Self {
            stream: Mutex::new(Some(stream)),
            opened_run_id: Mutex::new(None),
        })
    }

    fn run_id(&self) -> String {
        self.opened_run_id.lock().unwrap().clone().unwrap()
    }
}

impl BoxedStreamTransport for ChannelTransport {
    fn open_stream<'a>(
        &'a self,
        req: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        *self.opened_run_id.lock().unwrap() = Some(req.run_id);
        let stream = self.stream.lock().unwrap().take();
        Box::pin(async move {
            stream
                .map(|s| Box::new(s) as Box<dyn BoxedStream>)
                .ok_or_else(|| HostError::new("closed", "stream already opened"))
        })
    }
}

fn assert_err_code(sent: &[HostFrame], target: &str, expected: &str) {
    let found = sent
        .iter()
        .find(|f| matches!(f, HostFrame::ToolRes { id, .. } if id == target))
        .unwrap();
    assert!(matches!(
        found,
        HostFrame::ToolRes { error: Some(err), .. } if err.code == expected
    ));
}

#[tokio::test]
async fn return_image_inline_attaches_validated_images_and_rejects_bad_inputs() {
    let (state, host) = rig();
    let transport = MockStreamTransport::with_frames(vec![
        return_image_frame("1", "image/jpg", JPEG_1X1_B64, "chart.jpg"),
        return_image_frame("2", "image/svg+xml", PNG_1X1_B64, "bad.svg"),
        return_image_frame("3", "image/jpeg", PNG_1X1_B64, "mismatch.jpg"),
        return_image_frame("4", "image/png", PNG_1X1_B64, "second.png"),
        return_image_frame("5", "image/png", PNG_1X1_B64, "third.png"),
        return_image_frame("6", "image/png", PNG_1X1_B64, "fourth.png"),
        return_image_frame("7", "image/png", PNG_1X1_B64, "fifth.png"),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));

    let res = tool((&state, &host), "s1", "code_exec", json!({ "code": "snap()", "language": "js" })).await;
    assert!(res.ok);
    assert_eq!(res.images.len(), 4, "res={res:?} sent={:?}", transport.sent());
    assert_eq!(res.images[0].mime_type, "image/jpeg");
    assert_eq!(res.images[0].size_bytes, 160);
    assert!(res.images[0].id.starts_with("img_"));
    assert_eq!(res.images[1].size_bytes, 68);

    let sent = transport.sent();
    assert!(matches!(
        sent.iter().find(|f| matches!(f, HostFrame::ToolRes { id, .. } if id == "1")).unwrap(),
        HostFrame::ToolRes { result: Some(val), error: None, .. }
            if val["ok"] == true && val["mime_type"] == "image/jpeg" && val["size_bytes"] == 160
    ));
    assert_err_code(&sent, "2", "invalid_image");
    assert_err_code(&sent, "3", "invalid_image");
    assert_err_code(&sent, "7", "image_limit_exceeded");
}

#[test]
fn return_image_enforces_per_image_and_total_decoded_byte_limits() {
    let mut run_images = crate::boxed_tools::images::RunImages::default();
    let over_single = png_of_len(2 * 1024 * 1024 + 1);
    let err = run_images
        .add("r1", json!({ "mime_type": "image/png", "data_base64": over_single, "name": "big.png" }))
        .unwrap_err();
    assert_eq!(err.code, "image_too_large");

    let two_mib = png_of_len(2 * 1024 * 1024);
    run_images
        .add("r1", json!({ "mime_type": "image/png", "data_base64": two_mib, "name": "a.png" }))
        .unwrap();
    run_images
        .add("r1", json!({ "mime_type": "image/png", "data_base64": two_mib, "name": "b.png" }))
        .unwrap();
    let err = run_images
        .add("r1", json!({ "mime_type": "image/png", "data_base64": PNG_1X1_B64, "name": "c.png" }))
        .unwrap_err();
    assert_eq!(err.code, "image_limit_exceeded");
}

#[tokio::test]
async fn background_handoff_discards_images_and_rejects_post_handoff_return_image() {
    let (state, host) = rig();
    let (tx, rx) = mpsc::unbounded_channel();
    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    host.set_boxed_transport(ChannelTransport::new(ChannelStream { rx, sent_tx }));

    let state = Arc::new(state);
    let state_run = Arc::clone(&state);
    let host_run = Arc::clone(&host);
    let run_task = tokio::spawn(async move {
        tool(
            (&state_run, &host_run),
            "s1",
            "code_exec",
            json!({ "code": "slow()", "language": "js" }),
        )
        .await
    });

    tx.send(return_image_frame("1", "image/png", PNG_1X1_B64, "before.png"))
        .unwrap();
    let first_reply = sent_rx.recv().await.unwrap();
    assert!(matches!(
        first_reply,
        HostFrame::ToolRes {
            id,
            result: Some(ref val),
            error: None,
        } if id == "1" && val["ok"] == true
    ));

    host.set_interrupt("root");
    let bg_res = run_task.await.unwrap();
    assert!(bg_res.ok);
    assert!(bg_res.images.is_empty());
    assert!(
        bg_res.output.contains("1 inline image was discarded"),
        "{}",
        bg_res.output
    );

    tx.send(return_image_frame("2", "image/png", PNG_1X1_B64, "after.png"))
        .unwrap();
    let after_reply = sent_rx.recv().await.unwrap();
    assert!(matches!(
        after_reply,
        HostFrame::ToolRes {
            id,
            error: Some(ref err),
            ..
        } if id == "2" && err.code == "image_return_inline_only"
    ));
    tx.send(exit_ok()).unwrap();
}

#[tokio::test]
async fn host_subcall_strips_images_before_ws_encoding_and_keeps_next_subcall_working() {
    let (state, host) = rig();
    let big_png = png_of_len(1024 * 1024);
    host.push_tool_invoke_reply(0, Ok(json!({
        "ok": true,
        "summary": "screenshot",
        "output": "captured screen",
        "images": [{ "id": "img_sub_1", "name": "big.png", "mime_type": "image/png", "size_bytes": 1024 * 1024, "data_base64": big_png }]
    })));
    host.push_tool_invoke_reply(0, Ok(json!({ "ok": true, "summary": "second", "output": "second_ok" })));
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "capture_screen", json!({})),
        call_frame("2", "ping", json!({})),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));

    let res = tool((&state, &host), "s1", "code_exec", json!({ "code": "sub()", "language": "js" })).await;
    assert!(res.ok);

    let sent = transport.sent();
    let first = sent.iter().find(|f| matches!(f, HostFrame::ToolRes { id, .. } if id == "1")).unwrap();
    let raw_first = serde_json::to_string(first).unwrap();
    assert!(raw_first.len() < 1024, "zero image bytes may cross WS: {}", raw_first.len());
    assert!(raw_first.contains("captured screen"));
    assert!(raw_first.contains("omitted from nested tool call result"));

    let second = sent.iter().find(|f| matches!(f, HostFrame::ToolRes { id, .. } if id == "2")).unwrap();
    assert!(matches!(
        second,
        HostFrame::ToolRes { result: Some(val), error: None, .. } if val["output"] == "second_ok"
    ));
}

#[tokio::test]
async fn cancel_and_dropped_waiter_discard_staged_images_even_on_late_exit_zero() {
    let (state, host) = rig();
    let (tx, rx) = mpsc::unbounded_channel();
    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    let transport = ChannelTransport::new(ChannelStream { rx, sent_tx });
    host.set_boxed_transport(Arc::clone(&transport) as Arc<dyn BoxedStreamTransport>);
    let state = Arc::new(state);
    let state_run = Arc::clone(&state);
    let host_run = Arc::clone(&host);
    let run_task = tokio::spawn(async move {
        tool((&state_run, &host_run), "s1", "code_exec", json!({ "code": "slow()", "language": "js" })).await
    });

    tx.send(return_image_frame("1", "image/png", PNG_1X1_B64, "before.png")).unwrap();
    let _ = sent_rx.recv().await.unwrap();
    let run_id = transport.run_id();
    let _ = crate::manage::request_stop(host.as_ref(), &run_id, false, "cancel").await;
    tx.send(exit_ok()).unwrap();

    let res = run_task.await.unwrap();
    assert!(res.images.is_empty(), "late Exit(0) after cancel must never attach staged images");

    let (state2, host2) = rig();
    let (tx2, rx2) = mpsc::unbounded_channel();
    let (sent_tx2, mut sent_rx2) = mpsc::unbounded_channel();
    host2.set_boxed_transport(ChannelTransport::new(ChannelStream { rx: rx2, sent_tx: sent_tx2 }));
    let state2 = Arc::new(state2);
    let state2_run = Arc::clone(&state2);
    let host2_run = Arc::clone(&host2);
    let dropped_task = tokio::spawn(async move {
        tool((&state2_run, &host2_run), "s1", "code_exec", json!({ "code": "slow()", "language": "js" })).await
    });
    tx2.send(return_image_frame("1", "image/png", PNG_1X1_B64, "dropped.png")).unwrap();
    let _ = sent_rx2.recv().await.unwrap();
    dropped_task.abort();
    let _ = dropped_task.await;

    tx2.send(return_image_frame("2", "image/png", PNG_1X1_B64, "after_drop.png")).unwrap();
    let after = sent_rx2.recv().await.unwrap();
    assert!(matches!(
        after,
        HostFrame::ToolRes { id, error: Some(err), .. } if id == "2" && err.code == "image_return_inline_only"
    ));
    tx2.send(exit_ok()).unwrap();
}

async fn run_done_before_notify_race(
    args: Value,
    advance_ms: u64,
    advance_host_clock: bool,
) -> nacho_contracts::tools::InvokeToolRes {
    let (state, host) = rig();
    let (tx, rx) = mpsc::unbounded_channel();
    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    let transport = ChannelTransport::new(ChannelStream { rx, sent_tx });
    host.set_boxed_transport(Arc::clone(&transport) as Arc<dyn BoxedStreamTransport>);
    let state = Arc::new(state);
    let state_run = Arc::clone(&state);
    let host_run = Arc::clone(&host);
    let run_task = tokio::spawn(async move {
        tool((&state_run, &host_run), "s1", "code_exec", args).await
    });

    tx.send(return_image_frame("1", "image/png", PNG_1X1_B64, "done_race.png")).unwrap();
    let _ = sent_rx.recv().await.unwrap();
    let run_id = transport.run_id();
    let pause = host.pause_next("get_node");
    tx.send(exit_ok()).unwrap();
    pause.entered.notified().await;

    let row = crate::store::get_job(host.as_ref(), &run_id).await.unwrap().unwrap();
    assert_eq!(row.state, crate::store::JobState::Done);
    let handle = crate::host::Host::boxed_runs(host.as_ref())
        .get("s1", &run_id)
        .unwrap();
    assert!(handle.outcome().is_none(), "handle outcome must still be pending during pause");

    if advance_host_clock {
        host.advance(i64::try_from(advance_ms).unwrap());
    }
    tokio::time::advance(std::time::Duration::from_millis(advance_ms)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    pause.resume.notify_one();

    run_task.await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn done_before_handle_notify_preserves_inline_images() {
    let poll_res = run_done_before_notify_race(
        json!({ "code": "ok()", "language": "js" }),
        2_100,
        false,
    )
    .await;
    assert!(poll_res.ok);
    assert_eq!(poll_res.images.len(), 1, "inline image must survive WaitEnd::Stopped after Done");
    assert_eq!(poll_res.images[0].data_base64, PNG_1X1_B64);
    assert_eq!(poll_res.images[0].name, "done_race.png");

    let timeout_res = run_done_before_notify_race(
        json!({ "code": "ok()", "language": "js", "timeout_ms": 500 }),
        600,
        true,
    )
    .await;
    assert!(timeout_res.ok);
    assert_eq!(timeout_res.images.len(), 1, "inline image must survive refused timeout stop after Done");
    assert_eq!(timeout_res.images[0].data_base64, PNG_1X1_B64);
    assert_eq!(timeout_res.images[0].name, "done_race.png");
}
