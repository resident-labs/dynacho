use nacho_contracts::topics::AGENT_CANCEL_REQUESTED;
use serde_json::json;

use crate::api::on_event;
use crate::host::Host;
use crate::manifest::{
    LAUNCH_CLOCK_SKEW_MS, LAUNCH_WINDOW_MS, RESULT_TAIL, TOPIC_POLL, TOPIC_SESSION_CLOSED,
};
use crate::tests::mock_host::{rig, tool};
use crate::tools::mounted;

#[tokio::test]
async fn sandbox_start_returns_an_immediate_exit_and_bounded_tail_in_one_exec() {
    let tail = "x".repeat(RESULT_TAIL);
    for (code, output, expected_state) in [
        (0, "quick\n".to_owned(), "done"),
        (7, format!("old{tail}"), "failed"),
    ] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        host.finish_on_start(code, &output);
        let result = tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({ "command": "instant" }),
        )
        .await;
        let started = host.started();
        assert_eq!(started.len(), 1);
        assert_eq!(host.sandbox_calls().len(), 1);
        assert!(host.shells()[0].contains(&format!("tail -c {} ", RESULT_TAIL + 1)));
        assert_eq!(result.exit_code, Some(code));
        assert_eq!(result.ok, code == 0);
        assert_eq!(result.backend_used.as_deref(), Some("sandbox"));
        assert_eq!(host.row(&started[0])["state"], expected_state);
        assert!(host.timers().is_empty());
        if code == 0 {
            assert_eq!(result.output, output);
        } else {
            assert_eq!(
                result.output,
                format!(
                    "[output cut to the last 8 KiB; full output: /tmp/dyna-jobs/{}/out]\n{tail}",
                    started[0]
                )
            );
        }
    }
}

#[tokio::test]
async fn login_warnings_do_not_obscure_the_sandbox_completion_frame() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.finish_on_start(0, "quick\n");
    host.map_sandbox_launch_stdout(|frame| format!("profile warning\n{frame}stderr warning\n"));
    let result = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "instant" }),
    )
    .await;
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.output, "quick\n");
    assert_eq!(host.sandbox_calls().len(), 1);
    assert_eq!(host.row(&host.started()[0])["state"], "done");
}

#[tokio::test]
async fn missing_or_malformed_sandbox_completion_uses_the_wait_without_relaunch() {
    let bad_launch_outputs: [fn(String) -> String; 2] = [
        |_| "collection warning\n".to_owned(),
        |frame| frame.replace("cXVpY2sK", "not-base64!"),
    ];
    for transform in bad_launch_outputs {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        host.finish_on_start(0, "quick\n");
        host.map_sandbox_launch_stdout(transform);
        let result = tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({ "command": "instant" }),
        )
        .await;
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.output, "quick\n");
        assert_eq!(host.sandbox_calls().len(), 2);
        let started = host.started();
        assert_eq!(started.len(), 1);
        let row = host.row(&started[0]);
        assert_eq!(row["state"], "done");
        assert!(row["cause"].is_null());
        assert!(host.kills().is_empty());
    }
}

#[tokio::test]
async fn sandbox_job_returns_at_thirty_seconds_and_wakes_once_after_restart() {
    let (state, host) = rig();
    host.set_sandbox("router");
    let before = host.now_ms();
    let result = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90; echo done", "cwd": "/work" }),
    )
    .await;
    assert_eq!(host.now_ms() - before, 30_000);
    assert!(result.ok && result.exit_code.is_none());
    assert_eq!(host.sandbox_calls().len(), 2);
    assert!(host.shells()[1].starts_with("timeout 30 "));
    let id = host.started()[0].clone();
    assert!(
        result
            .output
            .contains(&format!("[job {id}] moved to the background"))
    );
    assert_eq!(host.cwds()[0], "/work");
    assert_eq!(host.row(&id)["sandbox_service"], "service.fake.box-a");

    host.set_sandbox("box-b");
    host.advance(15_000);
    host.write_out(&id, "still running\n");
    let output = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(output.output.starts_with("still running\n"));
    mounted(host.as_ref()).await;
    assert_eq!(host.row(&id)["state"], "running");
    assert!(host.notices().is_empty());

    host.advance(45_000);
    host.finish_job(&id, 0, "still running\ndone\n");
    let event = json!({ "job_id": id });
    on_event(host.as_ref(), TOPIC_POLL, event.clone()).await;
    on_event(host.as_ref(), TOPIC_POLL, event).await;
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["session_id"], "s1");
    assert_eq!(notices[0]["dedupe_key"], id);
    assert!(notices[0]["text"].as_str().unwrap().contains("done\n"));
    for (service, session) in host.sandbox_calls() {
        assert_eq!(service, "service.fake.box-a");
        assert_eq!(session, "s1");
    }
}

async fn stop(host: &crate::tests::mock_host::MockHost) {
    on_event(host, AGENT_CANCEL_REQUESTED, json!({ "session_id": "s1" })).await;
}

async fn poll(host: &crate::tests::mock_host::MockHost, id: &str) {
    on_event(host, TOPIC_POLL, json!({ "job_id": id })).await;
}

#[tokio::test]
async fn closing_during_launch_keeps_the_row_until_the_timer_stops_the_group() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_next("setsid");
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90" }),
    );
    let close = async {
        pause.entered.notified().await;
        let jobs = crate::store::session_jobs(host.as_ref(), "s1")
            .await
            .unwrap();
        let id = jobs[0].id.clone();
        assert_eq!(host.row(&id)["state"], "launching");
        host.mark_closed("s1");
        on_event(
            host.as_ref(),
            TOPIC_SESSION_CLOSED,
            json!({ "closed": ["s1"] }),
        )
        .await;
        poll(host.as_ref(), &id).await;
        assert_eq!(host.row(&id)["state"], "stopping");
        assert!(host.removed().is_empty());
        pause.resume.notify_one();
        id
    };
    let (result, id) = tokio::join!(run, close);
    assert_eq!(result.output, "Command cancelled.");
    assert!(host.kills().is_empty());
    poll(host.as_ref(), &id).await;
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.row(&id)["state"], "stopping");
    poll(host.as_ref(), &id).await;
    assert_eq!(host.row_count(), 0);
    assert!(host.notices().is_empty());
}

#[tokio::test]
async fn closing_during_inline_collect_stops_only_the_recorded_group_without_a_wake() {
    for (completed, reused) in [(false, false), (false, true), (true, false)] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        if completed {
            host.finish_on_start(0, "finished\n");
            host.map_sandbox_launch_stdout(|frame| {
                assert!(frame.contains(" ZmluaXNoZWQK@dyna-job-result:"));
                frame
            });
        }
        let pause = host.pause_inline_collect();
        let run = tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({ "command": "work" }),
        );
        let close = async {
            pause.entered.notified().await;
            let started = host.started();
            assert_eq!(started.len(), 1);
            assert_eq!(host.sandbox_calls().len(), 1);
            let id = started[0].clone();
            let row = host.row(&id);
            assert_eq!(row["state"], "launching");
            assert_eq!(row["dir"], format!("/tmp/dyna-jobs/{id}"));
            assert!(row["launch"].is_null());
            if reused {
                host.mark_group_reused(&id);
            }
            host.mark_closed("s1");
            on_event(
                host.as_ref(),
                TOPIC_SESSION_CLOSED,
                json!({ "closed": ["s1"] }),
            )
            .await;
            assert_eq!(host.row(&id)["state"], "stopping");
            assert!(host.removed().is_empty());
            pause.resume.notify_one();
            id
        };
        let (result, id) = tokio::join!(run, close);
        assert!(!result.ok);
        assert_eq!(result.output, "Command cancelled.");
        assert_eq!(host.row(&id)["state"], "stopping");
        assert!(host.kills().is_empty());
        poll(host.as_ref(), &id).await;
        if completed || reused {
            assert!(host.kills().is_empty());
        } else {
            assert_eq!(host.kills(), [host.pgid(&id)]);
            assert_eq!(host.row(&id)["state"], "stopping");
        }
        poll(host.as_ref(), &id).await;
        assert_eq!(host.started().as_slice(), std::slice::from_ref(&id));
        assert_eq!(host.row_count(), 0);
        assert_eq!(host.removed(), [format!("/tmp/dyna-jobs/{id}")]);
        assert!(host.notices().is_empty());
    }
}

#[tokio::test]
async fn no_pid_is_lost_only_after_launch_expiry_and_skew() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_next("setsid");
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90" }),
    );
    let cancel = async {
        pause.entered.notified().await;
        let jobs = crate::store::session_jobs(host.as_ref(), "s1")
            .await
            .unwrap();
        let id = &jobs[0].id;
        stop(host.as_ref()).await;
        host.advance(LAUNCH_WINDOW_MS + LAUNCH_CLOCK_SKEW_MS);
        poll(host.as_ref(), id).await;
        assert_eq!(host.row(id)["state"], "stopping");
        host.advance(1);
        poll(host.as_ref(), id).await;
        assert_eq!(host.row(id)["state"], "lost");
        pause.resume.notify_one();
    };
    let (result, ()) = tokio::join!(run, cancel);
    assert_eq!(result.output, "Command cancelled.");
    assert!(host.notices().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stopping_during_inline_collect_does_not_touch_background_jobs() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let args = json!({ "command": "sleep 90" });
    assert!(
        tool((&state, &host), "s1", "run_command", args.clone())
            .await
            .ok
    );
    let pause = host.pause_inline_collect();
    let before = tokio::time::Instant::now();
    let run = tool((&state, &host), "s1", "run_command", args);
    let cancel = async {
        pause.entered.notified().await;
        stop(host.as_ref()).await;
    };
    let (result, ()) = tokio::join!(run, cancel);
    let started = host.started();
    assert_eq!(result.output, "Command cancelled.");
    assert!(before.elapsed().as_secs() < 30);
    assert_eq!(host.sandbox_calls().len(), 3);
    assert!(host.kills().is_empty());
    assert_eq!(host.row(&started[1])["state"], "stopping");
    poll(host.as_ref(), &started[1]).await;
    assert_eq!(host.kills(), [host.pgid(&started[1])]);
    poll(host.as_ref(), &started[1]).await;
    assert_eq!(host.row(&started[1])["state"], "cancelled");
    assert_eq!(host.row(&started[0])["state"], "running");
    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": started[1] })).await;
    assert!(host.notices().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_message_hands_off_while_inline_collect_is_still_pending() {
    for who in ["The owner", "An ancestor"] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        let pause = host.pause_inline_collect();
        let before = tokio::time::Instant::now();
        let run = tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({ "command": "sleep 90" }),
        );
        let message = async {
            pause.entered.notified().await;
            let started = host.started();
            assert_eq!(started.len(), 1);
            let row = host.row(&started[0]);
            assert!(row["launch"].is_null());
            assert_eq!(row["dir"], format!("/tmp/dyna-jobs/{}", started[0]));
            host.set_interrupt(who);
        };
        let (result, ()) = tokio::join!(run, message);
        assert!(before.elapsed().as_secs() < 30);
        assert!(result.output.contains(&format!("{who} sent you a message")));
        assert!(result.output.contains("launching in the background"));
        let started = host.started();
        let id = &started[0];
        assert_eq!(host.row(id)["state"], "launching");
        assert_eq!(host.sandbox_calls().len(), 1);
        assert!(host.kills().is_empty());
        host.finish_job(id, 0, "finished\n");
        poll(host.as_ref(), id).await;
        poll(host.as_ref(), id).await;
        assert_eq!(host.started(), started);
        assert_eq!(host.notices().len(), 1);
    }
}

#[tokio::test]
async fn a_sandbox_job_that_exits_during_the_fallback_wait_returns_inline() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_next("timeout 30 sh");
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "do work" }),
    );
    let finish = async {
        pause.entered.notified().await;
        host.finish_job(&host.started()[0], 0, "finished\n");
        pause.resume.notify_one();
    };
    let (result, ()) = tokio::join!(run, finish);
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.output, "finished\n");
    assert_eq!(host.sandbox_calls().len(), 2);
    assert!(host.timers().is_empty());
}

#[tokio::test]
async fn inline_collect_and_legacy_fallback_use_the_remaining_foreground_budget() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_next("ensure");
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90", "timeout_ms": 12_000 }),
    );
    let launch = async {
        pause.entered.notified().await;
        host.advance(5_000);
        pause.resume.notify_one();
    };
    let (result, ()) = tokio::join!(run, launch);
    assert!(result.output.contains("stopped by its timeout after 12s"));
    assert_eq!(host.sandbox_calls().len(), 2);
    assert!(host.shells()[0].contains("timeout 7.000s "));
    assert!(host.shells()[1].starts_with("timeout 7 "));
}

#[tokio::test]
async fn a_raw_sandbox_wait_error_hands_off_without_another_wait() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.fail_exit_checks();
    let before = host.now_ms();
    let result = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90" }),
    )
    .await;
    assert_eq!(host.now_ms(), before);
    assert!(result.output.contains("moved to the background"));
    assert_eq!(host.sandbox_calls().len(), 2);
    assert_eq!(host.row(&host.started()[0])["state"], "running");
}

#[tokio::test]
async fn remount_schedules_other_jobs_even_when_one_sandbox_is_unavailable() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let args = json!({ "command": "sleep 90" });
    tool((&state, &host), "s1", "run_command", args.clone()).await;
    host.set_sandbox("box-b");
    tool((&state, &host), "s2", "run_command", args).await;
    let started = host.started();
    host.finish_job(&started[1], 0, "done");
    host.stop_sandbox("service.fake.box-a");
    let before = host.sandbox_calls().len();
    mounted(host.as_ref()).await;
    assert_eq!(host.sandbox_calls().len(), before);
    for (timer, id) in host.timers().iter().rev().take(2).rev().zip(&started) {
        assert_eq!(timer["input"]["payload"]["job_id"], *id);
    }
    for id in &started {
        on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    }
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["dedupe_key"], started[1]);
}

#[tokio::test]
async fn transient_stop_failure_is_retried_after_remount() {
    for room_wait in [true, false] {
        let (state, host) = rig();
        if !room_wait {
            host.without_room_waits();
        }
        host.set_sandbox("box-a");
        tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({ "command": "sleep 90" }),
        )
        .await;
        let id = &host.started()[0];
        tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "cancel", "id": id }),
        )
        .await;
        host.stop_sandbox("service.fake.box-a");
        poll(host.as_ref(), id).await;
        assert_eq!(host.row(id)["state"], "stopping");
        assert!(host.kills().is_empty());
        let before = host.sandbox_calls().len();
        mounted(host.as_ref()).await;
        assert_eq!(host.sandbox_calls().len(), before);
        assert_eq!(
            host.timers().last().unwrap()["input"]["payload"]["job_id"],
            *id
        );
        host.restore_sandbox();
        poll(host.as_ref(), id).await;
        assert_eq!(host.kills(), [host.pgid(id)]);
        assert_eq!(host.row(id)["state"], "stopping");
        poll(host.as_ref(), id).await;
        assert_eq!(host.row(id)["state"], "cancelled");
        let notices = host.notices();
        assert_eq!(notices.len(), usize::from(room_wait));
        if room_wait {
            assert_eq!(
                notices[0]["job_completion"],
                json!({"id": id, "status": "cancelled"}),
            );
        }
        poll(host.as_ref(), id).await;
        assert_eq!(host.kills(), [host.pgid(id)]);
        assert_eq!(host.notices(), notices);
    }
}

#[tokio::test]
async fn a_lost_sandbox_launch_reply_hands_off_without_signalling_or_relaunching() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.lose_sandbox_launch_reply();
    let result = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "do work" }),
    )
    .await;
    let started = host.started();
    assert_eq!(started.len(), 1);
    assert_eq!(host.sandbox_calls().len(), 1);
    let id = &started[0];
    assert!(result.ok && result.exit_code.is_none());
    assert_eq!(result.backend_used.as_deref(), Some("sandbox"));
    assert!(result.output.contains("launching in the background"));
    let row = host.row(id);
    assert_eq!(row["state"], "launching");
    assert_eq!(row["background"], true);
    assert_eq!(row["dir"], format!("/tmp/dyna-jobs/{id}"));
    assert_eq!(row["sandbox_service"], "service.fake.box-a");
    assert!(row["cause"].is_null());
    let timers = host.timers();
    assert_eq!(timers.len(), 1);
    on_event(
        host.as_ref(),
        TOPIC_POLL,
        timers[0]["input"]["payload"].clone(),
    )
    .await;
    assert_eq!(host.row(id)["state"], "running");
    assert!(host.notices().is_empty());

    host.finish_job(id, 0, "finished\n");
    poll(host.as_ref(), id).await;
    poll(host.as_ref(), id).await;
    let row = host.row(id);
    assert_eq!(row["state"], "done");
    assert_eq!(row["exit_code"], 0);
    assert_eq!(host.started(), started);
    assert!(host.kills().is_empty());
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["dedupe_key"], *id);
    assert!(notices[0]["text"].as_str().unwrap().contains("finished\n"));
}

#[tokio::test]
async fn remount_observes_a_claimed_launch_after_the_foreground_wait_is_dropped() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_inline_collect();
    {
        let run = tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({ "command": "work" }),
        );
        tokio::pin!(run);
        tokio::select! {
            () = pause.entered.notified() => {}
            _ = &mut run => panic!("foreground result was already returned"),
        }
    }
    let started = host.started();
    assert_eq!(started.len(), 1);
    assert_eq!(host.sandbox_calls().len(), 1);
    let id = &started[0];
    let row = host.row(id);
    assert_eq!(row["state"], "launching");
    assert_eq!(row["dir"], format!("/tmp/dyna-jobs/{id}"));
    assert!(row["launch"].is_null());
    assert_eq!(row["background"], false);
    assert!(host.timers().is_empty());
    mounted(host.as_ref()).await;
    assert_eq!(host.row(id)["state"], "launching");
    assert_eq!(host.row(id)["background"], true);
    assert_eq!(host.sandbox_calls().len(), 1);
    let timers = host.timers();
    assert_eq!(timers.len(), 1);
    let scheduled = &timers[0]["input"];
    assert_eq!(scheduled["topic"], TOPIC_POLL);
    assert_eq!(scheduled["delay_ms"], 0);
    assert_eq!(scheduled["payload"]["job_id"].as_str(), Some(id.as_str()));
    on_event(host.as_ref(), TOPIC_POLL, scheduled["payload"].clone()).await;
    assert_eq!(host.row(id)["state"], "running");
    host.finish_job(id, 0, "finished\n");
    poll(host.as_ref(), id).await;
    poll(host.as_ref(), id).await;
    assert_eq!(host.row(id)["state"], "done");
    assert_eq!(host.started(), started);
    assert!(host.kills().is_empty());
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["dedupe_key"].as_str(), Some(id.as_str()));
    assert!(notices[0]["text"].as_str().unwrap().contains("finished\n"));
}

#[tokio::test]
async fn a_definite_sandbox_refusal_fails_immediately_without_a_timer() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.refuse_sandbox_launch();
    let result = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "do work" }),
    )
    .await;
    assert!(!result.ok);
    assert_eq!(result.summary, "error [sandbox_exec_not_dispatched]");
    assert_eq!(result.output, "sandbox refused the launch");
    let jobs = crate::store::session_jobs(host.as_ref(), "s1")
        .await
        .unwrap();
    assert_eq!(jobs[0].state, crate::store::JobState::Failed);
    assert_eq!(jobs[0].cause.as_deref(), Some("launch"));
    assert_eq!(host.sandbox_calls().len(), 1);
    assert!(host.started().is_empty());
    assert!(host.timers().is_empty());
    assert!(host.kills().is_empty());
    assert!(host.notices().is_empty());
}

#[tokio::test]
async fn housekeeping_commands_omit_cwd_while_user_launch_keeps_explicit_cwd() {
    let (state, host) = rig();
    host.set_sandbox("router");
    let launched = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90", "cwd": "/work/repo" }),
    )
    .await;
    assert!(launched.ok);
    let id = host.started()[0].clone();
    host.write_out(&id, "still running\n");

    let output = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(output.ok);

    poll(host.as_ref(), &id).await;

    let stopped = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": id }),
    )
    .await;
    assert!(stopped.ok);
    poll(host.as_ref(), &id).await;

    let calls = host.sandbox_exec_args();
    assert!(
        calls.len() >= 5,
        "expected launch + wait + output + probe + stop, got {}",
        calls.len()
    );
    assert_eq!(calls[0]["cwd"], "/work/repo");
    for (idx, arguments) in calls.iter().enumerate().skip(1) {
        assert!(
            arguments.get("cwd").is_none(),
            "housekeeping call #{idx} unexpectedly sent cwd: {arguments}"
        );
    }
}

#[tokio::test]
async fn ensure_emits_compute_ready_for_container_and_skips_isolate() {
    let (_state, host) = rig();
    host.set_sandbox("box-a");
    let _ = crate::sandbox::ensure(host.as_ref(), "s1", false)
        .await
        .unwrap();
    let events = host.compute_ready_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["session_id"], "s1");
    assert_eq!(events[0]["provider_id"], "box-a");
    assert_eq!(events[0]["service"], "service.fake.box-a");
    assert_eq!(events[0]["generation"], "gen-1");
    assert_eq!(events[0]["workspace_id"], "ws-1");

    host.set_isolate_only("iso-a");
    let _ = crate::sandbox::ensure(host.as_ref(), "s2", false)
        .await
        .unwrap();
    assert_eq!(host.compute_ready_events().len(), 1);
}

#[tokio::test]
async fn ensure_fails_closed_when_container_identity_missing_or_ready_intercept_fails() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_sandbox_workspace_id(None);
    let err = crate::sandbox::ensure(host.as_ref(), "s1", false)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code, "compute_unavailable");
    assert!(host.compute_ready_events().is_empty());

    host.set_sandbox_workspace_id(Some("ws-1"));
    host.fail_compute_ready("checkout_conflict", "repo checkout conflict");
    let res = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo should-not-run" }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.output.contains("repo checkout conflict"));
    assert!(host.sandbox_calls().is_empty());
}

#[tokio::test]
async fn ensure_maps_workspace_lost_to_plain_message_without_clear_or_dispatch() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.queue_compute_ensure_error(Some(crate::host::HostError::new(
        "workspace_lost_unexpectedly",
        "container stopped without a committed workspace snapshot",
    )));
    let res = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo should-not-run" }),
    )
    .await;
    assert!(!res.ok);
    assert!(res.output.contains("compute workspace was lost"));
    assert!(res.output.contains("Uncommitted work in compute is gone"));
    assert!(res.output.contains("next call will re-hydrate"));
    assert_eq!(host.compute_ensure_calls(), 1);
    assert_eq!(host.compute_clear_calls(), 0);
    assert!(host.compute_ready_events().is_empty());
    assert!(host.started().is_empty());

    host.finish_on_start(0, "rehydrated-ok\n");
    let next = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo ok" }),
    )
    .await;
    assert!(next.ok);
    assert!(next.output.contains("rehydrated-ok"));
    assert_eq!(host.compute_ensure_calls(), 2);
    assert_eq!(host.compute_ready_events().len(), 1);
}
