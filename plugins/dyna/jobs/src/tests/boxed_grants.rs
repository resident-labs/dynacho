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
    let opened = transport.opened();
    assert_eq!(opened.len(), 1);
    let run_id = &opened[0].1;
    assert_eq!(output.backend_used.as_deref(), Some("sandbox"));
    assert_eq!(output.run_id.as_deref(), Some(run_id.as_str()));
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
    assert!(crate::store::has_background_key(host.as_ref(), "s1", &id).await.unwrap());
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
        let _ = tx.send(SandboxFrame::Cancelled);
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

#[tokio::test(start_paused = true)]
async fn ancestor_message_during_ensure_detaches_without_dropping_owner() {
    let (state, host) = rig();
    let transport = MockStreamTransport::with_frames(vec![
        SandboxFrame::Stdout {
            chunk: "finished-after-ensure\n".to_owned(),
        },
        SandboxFrame::Exit {
            code: 0,
            output_truncated: false,
        },
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let pause = host.pause_next("ensure");
    let run = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 'ok';", "description": "ensure detach", "language": "js" }),
    );
    let interrupt = async {
        pause.entered.notified().await;
        host.set_interrupt("Your parent root");
    };
    let (res, ()) = tokio::join!(run, interrupt);
    assert!(res.ok);
    assert!(res.output.contains("launching in the background"), "{}", res.output);
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    pause.resume.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(host.row(&id)["state"], "done");
    assert_eq!(host.notices().len(), 1);
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("finished-after-ensure")
    );
    host.assert_zero_legacy_calls();
}

#[tokio::test(start_paused = true)]
async fn transient_settlement_write_failure_retries_from_retained_terminal() {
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
        json!({ "code": "await work();", "description": "retry settle", "language": "js" }),
    )
    .await;
    assert!(res.ok && res.output.contains("moved to the background"));
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    host.fail_kv_put(Some("transient disk error"));
    tx.send(SandboxFrame::Stdout {
        chunk: "settled-on-retry\n".to_owned(),
    })
    .unwrap();
    tx.send(SandboxFrame::Exit {
        code: 0,
        output_truncated: false,
    })
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(host.row(&id)["state"], "running");
    assert!(!host.timers().is_empty());

    host.fail_kv_put(None);
    crate::poll::poll(host.as_ref(), &id).await.unwrap();
    assert_eq!(host.row(&id)["state"], "done");
    assert_eq!(host.notices().len(), 1);
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("settled-on-retry")
    );
}

#[tokio::test]
async fn output_over_256kib_advances_absolute_cursor_without_repeating_pages() {
    let (state, host) = rig();
    let evicted = "x".repeat(30_000);
    let retained_head = "A".repeat(8192);
    let retained_tail = "B".repeat(256 * 1024 - 8192);
    let transport = MockStreamTransport::with_frames(vec![
        SandboxFrame::Stdout {
            chunk: format!("{evicted}{retained_head}{retained_tail}"),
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
        json!({ "code": "return 'big';", "language": "js" }),
    )
    .await;
    assert!(res.ok);
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();

    let first = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(first.ok);
    assert!(first.output.contains("30000 bytes of earlier output were evicted"));
    assert!(first.output.contains(&retained_head));

    let second = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(second.ok);
    assert!(!second.output.contains("evicted"));
    assert!(!second.output.contains(&retained_head));
    assert!(second.output.contains("BBBB"));
}

#[tokio::test(start_paused = true)]
async fn restart_before_wake_retry_delivers_persisted_tail() {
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
        json!({ "code": "await work();", "description": "restart wake", "language": "js" }),
    )
    .await;
    assert!(res.ok);
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    host.fail_notices(1);
    tx.send(SandboxFrame::Stdout {
        chunk: "persisted-tail-line\n".to_owned(),
    })
    .unwrap();
    tx.send(SandboxFrame::Exit {
        code: 0,
        output_truncated: false,
    })
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(host.row(&id)["state"], "done");
    assert_eq!(host.row(&id)["woken"], false);

    crate::host::Host::boxed_runs(host.as_ref()).purge("s1", &id);
    crate::poll::poll(host.as_ref(), &id).await.unwrap();
    assert_eq!(host.row(&id)["woken"], true);
    assert_eq!(host.notices().len(), 1);
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("persisted-tail-line")
    );
}

#[tokio::test]
async fn restarted_stream_row_without_persisted_tail_reports_unavailable() {
    let (state, host) = rig();
    host.put_row(
        "loststream",
        json!({
            "id": "loststream",
            "session_id": "s1",
            "command": "return 1;",
            "description": "lost stream",
            "started_ms": 990_000,
            "state": "lost",
            "exit_code": null,
            "dir": "/tmp/dyna-jobs/loststream",
            "background": true,
            "woken": true,
            "timeout_ms": null,
            "cause": null,
            "ended_ms": 995_000,
            "read_offset": 0,
            "polls": 0,
            "sandbox_service": "service.fake.box-a",
            "kind": "boxed_script"
        }),
    );
    let missing = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": "loststream" }),
    )
    .await;
    assert!(!missing.ok);
    assert_eq!(missing.summary, "error [stream_output_unavailable]");
}

#[tokio::test(start_paused = true)]
async fn handoff_during_ensure_followed_by_ensure_failure_delivers_wake() {
    let (state, host) = rig();
    let transport = MockStreamTransport::with_frames(vec![SandboxFrame::Exit {
        code: 0,
        output_truncated: false,
    }]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let pause = host.pause_next("ensure");
    let run = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 1;", "description": "ensure fails", "language": "js" }),
    );
    let interrupt = async {
        pause.entered.notified().await;
        host.set_interrupt("Your parent root");
    };
    let (res, ()) = tokio::join!(run, interrupt);
    assert!(res.ok && res.output.contains("launching in the background"));
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    host.clear_sandbox();
    pause.resume.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "launch");
    assert_eq!(host.notices().len(), 1);
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("did not start")
    );
}

#[tokio::test(start_paused = true)]
async fn quick_foreground_exit_with_failed_terminal_kv_write_settles_on_poll_retry() {
    let (state, host) = rig();
    let (tx, rx) = mpsc::unbounded_channel();
    let transport = Arc::new(ChannelTransport {
        rx: Mutex::new(Some(rx)),
        sent: Arc::new(Mutex::new(Vec::new())),
    });
    host.set_boxed_transport(transport);
    let host_fail = Arc::clone(&host);
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        host_fail.fail_kv_put(Some("transient kv failure"));
        tx.send(SandboxFrame::Stdout {
            chunk: "quick-ok\n".to_owned(),
        })
        .unwrap();
        tx.send(SandboxFrame::Exit {
            code: 0,
            output_truncated: false,
        })
        .unwrap();
    });
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 'quick-ok';", "language": "js" }),
    )
    .await;
    trigger.await.unwrap();
    assert!(!res.ok);
    assert!(res.output.contains("failed to persist terminal outcome"));
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    assert_eq!(host.row(&id)["state"], "running");
    assert!(!crate::store::has_background_key(host.as_ref(), "s1", &id).await.unwrap());
    assert!(!host.timers().is_empty());

    host.fail_kv_put(None);
    crate::poll::poll(host.as_ref(), &id).await.unwrap();
    assert_eq!(host.row(&id)["state"], "done");
    assert_eq!(host.row(&id)["exit_code"], 0);
    assert_eq!(host.row(&id)["stream_tail"]["text"], "quick-ok\n");
    assert!(host.notices().is_empty());
}

#[tokio::test(start_paused = true)]
async fn reading_first_8kib_of_20kib_stream_then_dropping_ram_handle_reads_remaining_tail() {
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
        json!({ "code": "await stream20k();", "language": "js" }),
    )
    .await;
    assert!(res.ok);
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    let head = "H".repeat(8192);
    let mid = "M".repeat(4096);
    let tail = "T".repeat(8192);
    tx.send(SandboxFrame::Stdout {
        chunk: format!("{head}{mid}{tail}"),
    })
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    let first = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(first.ok && first.output.contains(&head));
    assert_eq!(host.row(&id)["read_offset"], 8192);

    tx.send(SandboxFrame::Exit {
        code: 0,
        output_truncated: true,
    })
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(host.row(&id)["stream_tail"]["start_offset"], 12288);
    assert_eq!(host.row(&id)["stream_tail"]["output_truncated"], true);

    crate::host::Host::boxed_runs(host.as_ref()).purge("s1", &id);
    let after_restart = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(after_restart.ok);
    assert!(
        after_restart
            .output
            .contains("4096 bytes of earlier output were evicted")
    );
    assert!(after_restart.output.contains(&tail));
    assert_eq!(host.row(&id)["read_offset"], 20480);
}

#[tokio::test(start_paused = true)]
async fn unacknowledged_cancel_disconnect_settles_to_lost_never_cancelled() {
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
        json!({ "code": "await hang();", "description": "cancel disconnect", "language": "js" }),
    )
    .await;
    assert!(res.ok);
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    let cancel = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": id }),
    )
    .await;
    assert!(cancel.ok);
    drop(tx);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(host.row(&id)["state"], "lost");
    assert_ne!(host.row(&id)["cause"], "cancelled");
    assert_eq!(host.notices().len(), 1);
    assert_eq!(host.notices()[0]["job_completion"]["status"], "finished");
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("disconnected before exit was confirmed")
    );
}

fn seed_boxed_row(host: &crate::tests::mock_host::MockHost, id: &str, description: &str) {
    host.put_row(
        id,
        json!({
            "id": id,
            "session_id": "s1",
            "command": "return 42;",
            "description": description,
            "started_ms": 990_000,
            "state": "running",
            "exit_code": null,
            "dir": format!("/tmp/dyna-jobs/{id}"),
            "background": false,
            "woken": false,
            "timeout_ms": null,
            "cause": null,
            "ended_ms": null,
            "read_offset": 0,
            "polls": 0,
            "sandbox_service": "service.fake.box-a",
            "kind": "boxed_script"
        }),
    );
}

#[tokio::test]
async fn restart_between_terminal_key_and_row_settlement_preserves_inline_and_detached_done() {
    for detached in [false, true] {
        let (state, host) = rig();
        let id = if detached { "det1" } else { "inl1" };
        seed_boxed_row(&host, id, "crash mid settle");
        crate::store::write_terminal_once(
            host.as_ref(),
            id,
            &crate::store::PersistedTerminal {
                terminal: crate::boxed_tools::StreamTerminal::Exit {
                    code: 0,
                    output_truncated: false,
                },
                tail: Some(crate::store::StreamTail {
                    text: "survived-restart\n".to_owned(),
                    start_offset: 0,
                    output_truncated: false,
                }),
            },
        )
        .await
        .unwrap();
        if detached {
            crate::store::write_background_key(host.as_ref(), "s1", id)
                .await
                .unwrap();
        }
        crate::poll::reconcile(host.as_ref()).await.unwrap();
        crate::poll::poll(host.as_ref(), id).await.unwrap();
        assert_eq!(host.row(id)["state"], "done");
        assert_eq!(host.row(id)["exit_code"], 0);
        assert_eq!(host.row(id)["stream_tail"]["text"], "survived-restart\n");
        let output = tool((&state, &host), "s1", "job", json!({ "action": "output", "id": id })).await;
        assert!(output.ok && output.output.contains("survived-restart"));
        if detached {
            let notices = host.notices();
            assert_eq!(notices.len(), 1);
            let notice = notices[0]["text"].as_str().unwrap();
            assert!(notice.contains("ended, exit 0") && notice.contains("survived-restart"));
        } else {
            assert!(!crate::store::has_background_key(host.as_ref(), "s1", id).await.unwrap());
            assert!(host.notices().is_empty());
        }
    }
}

#[tokio::test]
async fn reconcile_retries_adoption_before_settling_lost_on_transient_failure() {
    let (_, host) = rig();
    seed_boxed_row(&host, "rec1", "transient adopt");
    host.fail_kv_put(Some("transient kv"));
    crate::poll::reconcile(host.as_ref()).await.unwrap();
    assert!(!host.timers().is_empty());
    assert_eq!(host.row("rec1")["state"], "running");

    crate::api::on_event(
        host.as_ref(),
        crate::manifest::TOPIC_POLL,
        json!({ "job_id": "rec1" }),
    )
    .await;
    assert_eq!(host.row("rec1")["state"], "running");
    assert!(!crate::store::has_terminal(host.as_ref(), "rec1").await.unwrap());
    assert!(!crate::store::has_background_key(host.as_ref(), "s1", "rec1").await.unwrap());

    host.fail_kv_put(None);
    crate::poll::poll(host.as_ref(), "rec1").await.unwrap();
    assert!(crate::store::has_background_key(host.as_ref(), "s1", "rec1").await.unwrap());
    assert_eq!(host.row("rec1")["state"], "lost");
    assert_eq!(host.notices().len(), 1);
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("disconnected before exit was confirmed")
    );
}

#[tokio::test]
async fn confirmed_empty_output_survives_restart_as_empty_not_unavailable() {
    let (state, host) = rig();
    let transport = MockStreamTransport::with_frames(vec![SandboxFrame::Exit {
        code: 0,
        output_truncated: false,
    }]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return undefined;", "language": "js" }),
    )
    .await;
    assert!(res.ok && res.output.is_empty());
    let id = crate::store::session_jobs(host.as_ref(), "s1").await.unwrap()[0]
        .id
        .clone();
    crate::host::Host::boxed_runs(host.as_ref()).purge("s1", &id);
    let output = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(output.ok, "{}", output.output);
    assert!(output.output.contains("no new output"));
}

fn seed_done_boxed_row(host: &crate::tests::mock_host::MockHost, id: &str, started_ms: i64) {
    host.put_row(
        id,
        json!({
            "id": id,
            "session_id": "s1",
            "command": "return 0;",
            "description": "done",
            "started_ms": started_ms,
            "state": "done",
            "exit_code": 0,
            "dir": format!("/tmp/dyna-jobs/{id}"),
            "background": false,
            "woken": false,
            "timeout_ms": null,
            "cause": null,
            "ended_ms": started_ms + 1_000,
            "read_offset": 0,
            "polls": 0,
            "sandbox_service": "service.fake.box-a",
            "kind": "boxed_script"
        }),
    );
}

#[tokio::test]
async fn pending_background_query_and_pruning_follow_boxed_keys_without_rooms_wait() {
    let (state, host) = rig();
    seed_boxed_row(&host, "bg0", "awaiting wake");
    assert!(
        crate::store::begin_boxed_background(host.as_ref(), "bg0")
            .await
            .unwrap()
            .is_some()
    );
    host.put_row(
        "ws0",
        json!({
            "id": "ws0", "session_id": "s1", "command": "sleep 10", "description": "ws",
            "started_ms": 980_500, "state": "running", "exit_code": null,
            "dir": "/tmp/dyna-jobs/ws0", "background": true, "woken": false,
            "timeout_ms": null, "cause": null, "ended_ms": null, "read_offset": 0,
            "polls": 0, "sandbox_service": "service.fake.box-a"
        }),
    );
    let query = (crate::manifest::SERVICE, "has_pending_background");
    let pending = crate::api::dispatch(&state, host.as_ref(), query, json!({ "session_id": "s1" }))
        .await
        .unwrap();
    assert_eq!(pending, json!({ "pending": true, "count": 1 }));

    crate::store::write_terminal_once(
        host.as_ref(),
        "bg0",
        &crate::store::PersistedTerminal {
            terminal: crate::boxed_tools::StreamTerminal::Exit {
                code: 0,
                output_truncated: false,
            },
            tail: None,
        },
    )
    .await
    .unwrap();
    let after = crate::api::dispatch(&state, host.as_ref(), query, json!({ "session_id": "s1" }))
        .await
        .unwrap();
    assert_eq!(after, json!({ "pending": false, "count": 0 }));
    assert!(crate::store::has_background_key(host.as_ref(), "s1", "bg0").await.unwrap());

    seed_done_boxed_row(&host, "bg0", 980_000);
    for i in 0..=crate::manifest::KEEP_FINISHED {
        seed_done_boxed_row(&host, &format!("fin{i}"), 990_000 + i64::try_from(i).unwrap());
    }
    crate::store::prune_finished(host.as_ref(), "s1").await.unwrap();
    assert!(crate::store::get_job(host.as_ref(), "bg0").await.unwrap().is_some());
    assert!(crate::store::get_job(host.as_ref(), "fin0").await.unwrap().is_none());

    crate::store::write_wake_key(host.as_ref(), "bg0").await.unwrap();
    seed_done_boxed_row(&host, "fin_extra", 999_000);
    crate::store::prune_finished(host.as_ref(), "s1").await.unwrap();
    assert!(crate::store::get_job(host.as_ref(), "bg0").await.unwrap().is_none());
    assert!(!crate::store::has_background_key(host.as_ref(), "s1", "bg0").await.unwrap());
}

struct MalformedKvListHost(Arc<crate::tests::mock_host::MockHost>);

impl crate::host::Host for MalformedKvListHost {
    fn clone_host(&self) -> Arc<dyn crate::host::Host> {
        Arc::new(Self(Arc::clone(&self.0)))
    }

    fn gate(&self) -> &crate::host::Gate {
        self.0.gate()
    }

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: serde_json::Value,
    ) -> HostFuture<'a, Result<serde_json::Value, HostError>> {
        if method == "kv_list" {
            return Box::pin(async { Ok(json!({ "unexpected": [] })) });
        }
        self.0.call(service, method, input)
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        payload: serde_json::Value,
    ) -> HostFuture<'a, Result<serde_json::Value, HostError>> {
        self.0.emit(topic, payload)
    }

    fn job_wait(
        &self,
        event: dyna_session_contracts::JobWait,
    ) -> HostFuture<'_, Result<bool, HostError>> {
        self.0.job_wait(event)
    }

    fn boxed_runs(&self) -> &crate::boxed_tools::BoxedRuns {
        self.0.boxed_runs()
    }

    fn pending_ensures(&self) -> &crate::sandbox::PendingEnsures {
        self.0.pending_ensures()
    }

    fn subcall_sink(&self) -> &crate::boxed_tools::SubcallSink {
        self.0.subcall_sink()
    }

    fn sleep(&self, ms: u64) -> HostFuture<'_, ()> {
        self.0.sleep(ms)
    }
}

#[tokio::test]
async fn pending_background_count_rejects_malformed_kv_list_response() {
    let (_, host) = rig();
    let bad = MalformedKvListHost(host);
    let err = crate::store::pending_background_count(&bad, "s1")
        .await
        .unwrap_err();
    assert_eq!(err.code, "deserialize");
}

#[tokio::test]
async fn failed_background_delete_keeps_terminal_and_row_intact_until_retry() {
    let (_, host) = rig();
    seed_boxed_row(&host, "bgdel", "prune retry");
    assert!(
        crate::store::begin_boxed_background(host.as_ref(), "bgdel")
            .await
            .unwrap()
            .is_some()
    );
    crate::store::write_terminal_once(
        host.as_ref(),
        "bgdel",
        &crate::store::PersistedTerminal {
            terminal: crate::boxed_tools::StreamTerminal::Exit {
                code: 0,
                output_truncated: false,
            },
            tail: None,
        },
    )
    .await
    .unwrap();
    crate::store::write_wake_key(host.as_ref(), "bgdel")
        .await
        .unwrap();
    seed_done_boxed_row(&host, "bgdel", 980_000);
    for i in 0..crate::manifest::KEEP_FINISHED {
        seed_done_boxed_row(&host, &format!("keep{i}"), 990_000 + i64::try_from(i).unwrap());
    }

    host.fail_kv_delete(Some("transient delete failure"));
    assert!(crate::store::prune_finished(host.as_ref(), "s1").await.is_err());
    assert!(crate::store::get_job(host.as_ref(), "bgdel").await.unwrap().is_some());
    assert!(crate::store::has_terminal(host.as_ref(), "bgdel").await.unwrap());
    assert_eq!(
        crate::store::pending_background_count(host.as_ref(), "s1")
            .await
            .unwrap(),
        0
    );

    host.fail_kv_delete(None);
    crate::store::prune_finished(host.as_ref(), "s1").await.unwrap();
    assert!(crate::store::get_job(host.as_ref(), "bgdel").await.unwrap().is_none());
    assert!(!crate::store::has_background_key(host.as_ref(), "s1", "bgdel").await.unwrap());
    assert!(!crate::store::has_terminal(host.as_ref(), "bgdel").await.unwrap());
    assert_eq!(
        crate::store::pending_background_count(host.as_ref(), "s1")
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn concurrent_prune_during_pending_background_count_never_false_counts() {
    let (_, host) = rig();
    seed_boxed_row(&host, "race1", "concurrent prune");
    assert!(
        crate::store::begin_boxed_background(host.as_ref(), "race1")
            .await
            .unwrap()
            .is_some()
    );
    crate::store::write_terminal_once(
        host.as_ref(),
        "race1",
        &crate::store::PersistedTerminal {
            terminal: crate::boxed_tools::StreamTerminal::Exit {
                code: 0,
                output_truncated: false,
            },
            tail: None,
        },
    )
    .await
    .unwrap();
    crate::store::write_wake_key(host.as_ref(), "race1")
        .await
        .unwrap();
    seed_done_boxed_row(&host, "race1", 980_000);
    for i in 0..crate::manifest::KEEP_FINISHED {
        seed_done_boxed_row(&host, &format!("keep{i}"), 990_000 + i64::try_from(i).unwrap());
    }

    let pause = host.pause_next("kv_get");
    let count_task = crate::store::pending_background_count(host.as_ref(), "s1");
    let prune_task = async {
        pause.entered.notified().await;
        crate::store::prune_finished(host.as_ref(), "s1").await.unwrap();
        pause.resume.notify_one();
    };
    let (count, ()) = tokio::join!(count_task, prune_task);
    assert_eq!(count.unwrap(), 0);
}

#[tokio::test]
async fn first_boxed_background_key_posts_one_quiet_scope_notice() {
    let (_state, host) = rig();
    seed_boxed_row(&host, "bgfeed", "private description");
    for _ in 0..2 {
        assert!(
            crate::store::begin_boxed_background(host.as_ref(), "bgfeed")
                .await
                .unwrap()
                .is_some()
        );
    }
    assert_eq!(
        host.feed_notices(),
        [json!({
            "session_id": "",
            "scope_id": "room-of-s1",
            "text": "Job bgfeed moved to the background",
            "kind": "job",
            "wake": false,
            "immediate": false,
            "dedupe_key": "job-background:bgfeed",
        })]
    );
    assert!(host.notices().is_empty());
}
