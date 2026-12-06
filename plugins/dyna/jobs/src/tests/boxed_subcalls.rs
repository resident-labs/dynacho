use std::sync::Arc;
use std::time::Duration;

use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord, EVENT_BOXED_SUBCALL};
use serde_json::{Value, json};

use crate::boxed_tools::{HostFrame, SandboxFrame};
use crate::host::HostError;
use crate::tests::mock_host::{MockHost, MockStreamTransport, SharedMockTransport, rig, tool};

const SECRET: &str = "PRIVATE_SECRET_MARKER";

async fn wait_subcalls(host: &MockHost, expected: usize) -> Vec<(Value, BoxedSubcallRecord)> {
    for _ in 0..100 {
        let found = read_subcalls(host);
        if found.len() >= expected {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    read_subcalls(host)
}

fn read_subcalls(host: &MockHost) -> Vec<(Value, BoxedSubcallRecord)> {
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
async fn boxed_subcall_records_only_host_validated_metadata_never_private_strings() {
    let (state, host) = rig();
    host.push_tool_invoke_reply(
        42,
        Ok(json!({
            "ok": true,
            "summary": format!("Found 3 matches for {SECRET}"),
            "output": format!("stdout: {SECRET}"),
            "file_path": format!("/private/{SECRET}/file.rs")
        })),
    );
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "search_files", json!({ "query": SECRET })),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));
    let res = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "await tools.search_files({});", "language": "js" }),
    )
    .await;
    assert!(res.ok);

    let run_id = &transport.opened()[0].1;
    let events = wait_subcalls(&host, 1).await;
    assert_eq!(events.len(), 1);
    let (raw, record) = &events[0];
    assert_eq!(raw["session_id"], "s1");
    assert_eq!(record.run_id, *run_id);
    assert!(record.subcall_id.starts_with("sub_"));
    assert_eq!(record.tool, "search_files");
    assert_eq!(record.outcome, BoxedSubcallOutcome::Ok);
    assert_eq!(record.finished_at_ms - record.started_at_ms, 42);
    assert_eq!(record.duration_ms, 42);
    let obj = raw["payload"].as_object().unwrap();
    assert_eq!(obj.len(), 7);
    assert!(!serde_json::to_string(raw).unwrap().contains(SECRET));
}

#[tokio::test]
async fn boxed_subcall_maps_ok_false_invoke_error_and_broken_auth_hook_to_error() {
    let (state, host) = rig();
    host.push_tool_invoke_reply(
        18,
        Ok(json!({
            "ok": false,
            "summary": format!("pending approval {SECRET}"),
            "output": format!("stderr: {SECRET}")
        })),
    );
    host.push_tool_invoke_reply(
        7,
        Err(HostError::new("tool_boom", format!("boom {SECRET}"))),
    );
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "hostexec", json!({ "cmd": SECRET })),
        call_frame("2", "broken_tool", json!({ "arg": SECRET })),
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

    let events = wait_subcalls(&host, 2).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].1.outcome, BoxedSubcallOutcome::Error);
    assert_eq!(events[0].1.duration_ms, 18);
    assert_eq!(events[1].1.outcome, BoxedSubcallOutcome::Error);
    assert_eq!(events[1].1.duration_ms, 7);
    assert_ne!(events[0].1.subcall_id, events[1].1.subcall_id);
    for (raw, _) in &events {
        assert!(!serde_json::to_string(raw).unwrap().contains(SECRET));
    }

    host.set_boxed_call_hook_error(Some(HostError::new(
        "hook_down",
        format!("admission failed {SECRET}"),
    )));
    let hook_transport = MockStreamTransport::with_frames(vec![
        call_frame("3", "post", json!({ "text": SECRET })),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&hook_transport)));
    let res2 = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 0;", "language": "js" }),
    )
    .await;
    assert!(res2.ok);

    let all = wait_subcalls(&host, 3).await;
    assert_eq!(all.len(), 3);
    assert_eq!(all[2].1.tool, "post");
    assert_eq!(all[2].1.outcome, BoxedSubcallOutcome::Error);
    assert!(!serde_json::to_string(&all[2].0).unwrap().contains(SECRET));
}

#[tokio::test]
async fn boxed_subcall_records_denied_only_for_real_denials_and_skips_invalid_tool_names() {
    let (state, host) = rig();
    host.set_boxed_tool_exclusions(&["secret_*"]);
    host.set_boxed_call_denial(Some(&format!("denied because {SECRET}")));
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "code_exec", json!({ "code": SECRET })),
        call_frame("2", "secret_tool", json!({ "token": SECRET })),
        call_frame("3", "post", json!({ "text": SECRET, "end_turn": true })),
        call_frame("4", "invalid tool name!", json!({ "text": SECRET })),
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

    let events = wait_subcalls(&host, 3).await;
    assert_eq!(events.len(), 3);
    for (idx, expected_tool) in ["code_exec", "secret_tool", "post"].into_iter().enumerate() {
        let (raw, rec) = &events[idx];
        assert_eq!(rec.tool, expected_tool);
        assert_eq!(rec.outcome, BoxedSubcallOutcome::Denied);
        assert!(!serde_json::to_string(raw).unwrap().contains(SECRET));
    }
}

#[tokio::test]
async fn stalled_append_event_never_blocks_tool_reply_or_subsequent_calls() {
    let (state, host) = rig();
    let pause = host.pause_next("append_event");
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "read_file", json!({ "path": "a.rs" })),
        call_frame("2", "list_files", json!({ "path": "." })),
        exit_ok(),
    ]);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&transport)));

    let res = tokio::time::timeout(
        Duration::from_secs(2),
        tool(
            (&state, &host),
            "s1",
            "code_exec",
            json!({ "code": "return 'ok';", "language": "js" }),
        ),
    )
    .await
    .expect("code_exec must not block on stalled append_event");
    assert!(res.ok);
    assert_eq!(host.tool_calls().len(), 2);
    let sent = transport.sent();
    assert_eq!(sent.len(), 2);
    assert!(matches!(
        &sent[0],
        HostFrame::ToolRes {
            result: Some(_),
            error: None,
            ..
        }
    ));
    assert!(matches!(
        &sent[1],
        HostFrame::ToolRes {
            result: Some(_),
            error: None,
            ..
        }
    ));

    tokio::time::timeout(Duration::from_secs(1), pause.entered.notified())
        .await
        .expect("first append_event should be held open");
    assert!(read_subcalls(&host).is_empty());
    pause.resume.notify_one();

    let events = wait_subcalls(&host, 2).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].1.tool, "read_file");
    assert_eq!(events[1].1.tool, "list_files");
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
    let HostFrame::ToolRes { result, error, .. } = &sent[0] else {
        panic!("expected ToolRes frame");
    };
    assert!(result.is_some() && error.is_none());
}

#[tokio::test]
async fn unmount_aborts_drainer_discards_queued_subcalls_and_rejects_new_sends() {
    let (state, host) = rig();
    let pause = host.pause_next("append_event");
    let transport = MockStreamTransport::with_frames(vec![
        call_frame("1", "read_file", json!({ "path": "a.rs" })),
        call_frame("2", "list_files", json!({ "path": "." })),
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
    tokio::time::timeout(Duration::from_secs(1), pause.entered.notified())
        .await
        .expect("first append_event should be held open");

    crate::tools::unmounted(host.as_ref()).await;
    let rejected = crate::host::Host::subcall_sink(host.as_ref()).try_send(
        host.as_ref(),
        "s1".to_owned(),
        BoxedSubcallRecord {
            run_id: "j_after".to_owned(),
            subcall_id: "sub_after".to_owned(),
            tool: "post".to_owned(),
            outcome: BoxedSubcallOutcome::Ok,
            started_at_ms: 1,
            finished_at_ms: 2,
            duration_ms: 1,
        },
    );
    assert!(!rejected);

    pause.resume.notify_one();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let drained = read_subcalls(&host);
    assert!(
        drained.iter().all(|(_, rec)| rec.tool != "list_files" && rec.tool != "post"),
        "queued or post-unmount subcalls must not drain after unmount: {drained:?}"
    );
}

#[tokio::test]
async fn successive_runs_share_single_mount_wide_64_row_subcall_bound() {
    let (state, host) = rig();
    let pause = host.pause_next("append_event");

    let mut run1_frames: Vec<SandboxFrame> = (0..40)
        .map(|i| call_frame(&format!("r1_{i}"), "read_file", json!({ "path": "a.rs" })))
        .collect();
    run1_frames.push(exit_ok());
    let t1 = MockStreamTransport::with_frames(run1_frames);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&t1)));
    let res1 = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 1;", "language": "js" }),
    )
    .await;
    assert!(res1.ok);
    tokio::time::timeout(Duration::from_secs(1), pause.entered.notified())
        .await
        .expect("first append_event should hold drainer open");

    let mut run2_frames: Vec<SandboxFrame> = (0..40)
        .map(|i| call_frame(&format!("r2_{i}"), "list_files", json!({ "path": "." })))
        .collect();
    run2_frames.push(exit_ok());
    let t2 = MockStreamTransport::with_frames(run2_frames);
    host.set_boxed_transport(SharedMockTransport::new(Arc::clone(&t2)));
    let res2 = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return 2;", "language": "js" }),
    )
    .await;
    assert!(res2.ok);

    pause.resume.notify_one();
    let events = wait_subcalls(&host, 65).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let final_events = read_subcalls(&host);
    assert_eq!(events.len(), 65);
    assert_eq!(final_events.len(), 65);
    let run1_count = final_events
        .iter()
        .filter(|(_, rec)| rec.tool == "read_file")
        .count();
    let run2_count = final_events
        .iter()
        .filter(|(_, rec)| rec.tool == "list_files")
        .count();
    assert_eq!(run1_count, 40);
    assert_eq!(run2_count, 25);
}

#[cfg(feature = "native")]
struct RequiredServicesStub;

#[cfg(feature = "native")]
impl nacho_kernel::PluginInstance for RequiredServicesStub {
    fn describe(&self) -> nacho_kernel::Manifest {
        nacho_kernel::Manifest {
            id: "test.jobs.deps".to_owned(),
            version: "0.1.0".to_owned(),
            provides: crate::manifest::REQUIRES.map(str::to_owned).to_vec(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: nacho_kernel::Context,
        _: nacho_kernel::Payload,
    ) -> nacho_kernel::BoxFuture<'a, Result<(), nacho_kernel::KernelError>> {
        Box::pin(async move {
            for svc in crate::manifest::REQUIRES {
                let _ = ctx.provide_service(svc)?;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: nacho_kernel::Payload,
    ) -> nacho_kernel::BoxFuture<'a, Result<nacho_kernel::Payload, nacho_kernel::KernelError>> {
        Box::pin(async { nacho_kernel::Payload::json(&json!({ "entries": [] })) })
    }
}

#[cfg(feature = "native")]
#[tokio::test]
async fn remount_allocates_fresh_subcall_sink_and_permanently_rejects_old_mount_producer() {
    use nacho_kernel::{Kernel, Payload, PluginInstance};

    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(RequiredServicesStub), Payload::empty())
        .await
        .unwrap();
    let plugin = Arc::new(crate::DynaJobsNativePlugin::new());
    kernel
        .register_plugin(
            Arc::clone(&plugin) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await
        .unwrap();
    let old_sink = plugin.current_subcall_sink().unwrap();

    kernel.unload(crate::manifest::ID).await.unwrap();
    assert!(plugin.current_subcall_sink().is_none());

    kernel
        .register_plugin(
            Arc::clone(&plugin) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await
        .unwrap();
    let new_sink = plugin.current_subcall_sink().unwrap();
    assert!(!Arc::ptr_eq(&old_sink, &new_sink));

    let (_, host) = rig();
    let old_accepted = old_sink.try_send(
        host.as_ref(),
        "s1".to_owned(),
        BoxedSubcallRecord {
            run_id: "j_old".to_owned(),
            subcall_id: "sub_old".to_owned(),
            tool: "read_file".to_owned(),
            outcome: BoxedSubcallOutcome::Ok,
            started_at_ms: 1,
            finished_at_ms: 2,
            duration_ms: 1,
        },
    );
    assert!(!old_accepted);

    let new_accepted = new_sink.try_send(
        host.as_ref(),
        "s1".to_owned(),
        BoxedSubcallRecord {
            run_id: "j_new".to_owned(),
            subcall_id: "sub_new".to_owned(),
            tool: "list_files".to_owned(),
            outcome: BoxedSubcallOutcome::Ok,
            started_at_ms: 10,
            finished_at_ms: 25,
            duration_ms: 15,
        },
    );
    assert!(new_accepted);

    let drained = wait_subcalls(&host, 1).await;
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].1.run_id, "j_new");
    assert_eq!(drained[0].1.tool, "list_files");
}
