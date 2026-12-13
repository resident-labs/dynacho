use std::sync::Arc;
use std::time::Duration;

use nacho_contracts::topics::AGENT_CANCEL_REQUESTED;
use serde_json::{Value, json};

use crate::api::on_event;
use crate::manifest::{LAUNCH_CLOCK_SKEW_MS, LAUNCH_WINDOW_MS, TOPIC_POLL, TOPIC_SESSION_CLOSED};
use crate::state::JobsState;
use crate::store::session_jobs;
use crate::tests::mock_host::{MockHost, rig, tool};
use crate::tools::mounted;

async fn poll(host: &MockHost, id: &str) {
    on_event(host, TOPIC_POLL, json!({ "job_id": id })).await;
}

async fn only_job(host: &MockHost) -> String {
    let jobs = session_jobs(host, "s1").await.unwrap();
    assert_eq!(jobs.len(), 1);
    jobs[0].id.clone()
}

async fn handed_off_at_the_deadline_paused(
    state: &JobsState,
    host: &Arc<MockHost>,
    arguments: Value,
) -> (String, Arc<crate::tests::mock_host::Pause>) {
    host.set_sandbox("box-a");
    let pause = host.pause_next("ensure");
    let run = tool((state, host), "s1", "run_command", arguments);
    let before = tokio::time::Instant::now();
    let (result, ()) = tokio::join!(run, pause.entered.notified());
    assert_eq!(before.elapsed().as_secs(), 30);
    assert!(result.ok);
    assert!(result.output.contains("launching in the background"));
    assert!(!result.output.contains("keeps running"));
    let id = only_job(host).await;
    assert_eq!(host.row(&id)["state"], "launching");
    assert!(host.row(&id)["dir"].is_null());
    assert!(host.started().is_empty());
    (id, pause)
}

async fn handed_off_at_the_deadline(
    state: &JobsState,
    host: &Arc<MockHost>,
    arguments: Value,
) -> String {
    let (id, pause) = handed_off_at_the_deadline_paused(state, host, arguments).await;
    pause.resume.notify_one();
    id
}

async fn assert_runs_to_completion(host: &Arc<MockHost>, id: &str) {
    poll(host, id).await;
    assert_eq!(host.started(), [id.to_owned()]);
    assert_eq!(host.row(id)["state"], "running");
    assert_eq!(host.row(id)["dir"], format!("/tmp/dyna-jobs/{id}"));
    assert!(host.row(id)["cause"].is_null());
    assert!(host.notices().is_empty());
    host.finish_job(id, 0, "built\n");
    poll(host, id).await;
    assert_eq!(host.row(id)["state"], "done");
    assert_eq!(host.row(id)["exit_code"], 0);
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("ended, exit 0"));
    assert!(text.contains("built"));
    assert_eq!(host.started().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn readiness_that_outlasts_the_deadline_still_runs_the_command() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "sleep 90" })).await;
    assert_eq!(
        host.activity_calls().last(),
        Some(&crate::tests::activity::event(
            "s1",
            format!("Job {id} moved to the background"),
        )),
    );
    assert_runs_to_completion(&host, &id).await;
}

#[tokio::test(start_paused = true)]
async fn readiness_that_finishes_after_the_handoff_runs_the_command_once() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_next("ensure");
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90" }),
    );
    let (_, ()) = tokio::join!(run, pause.entered.notified());
    let id = only_job(&host).await;
    pause.resume.notify_one();
    tokio::task::yield_now().await;
    assert!(host.started().is_empty());
    assert_runs_to_completion(&host, &id).await;
}

async fn assert_early_handoff(during_prune: bool) {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let insert = host.pause_next("kv_put");
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo ready" }),
    );
    let interrupt = async {
        insert.entered.notified().await;
        if during_prune {
            let prune = host.pause_next("kv_list");
            insert.resume.notify_one();
            prune.entered.notified().await;
            host.set_interrupt("Your parent root");
        } else {
            host.set_interrupt("Your parent root");
            insert.resume.notify_one();
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, interrupt)
    })
    .await
    .unwrap();
    assert!(result.ok);
    assert!(
        result
            .output
            .contains("Your parent root sent you a message; launching in the background")
    );
    assert!(host.started().is_empty());
    let id = only_job(&host).await;
    assert_runs_to_completion(&host, &id).await;
    assert_eq!(host.compute_ensure_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn message_before_first_launch_poll_preserves_admission() {
    assert_early_handoff(false).await;
}

#[tokio::test(start_paused = true)]
async fn message_while_launch_is_pruning_preserves_admission() {
    assert_early_handoff(true).await;
}

#[tokio::test(start_paused = true)]
async fn prune_failure_after_handoff_removes_pending_admission() {
    use crate::host::Host;

    let (state, host) = rig();
    let (id, pause) =
        handed_off_at_the_deadline_paused(&state, &host, json!({ "command": "echo must-not-run" }))
            .await;
    let mut finished = host.row(&id);
    finished["state"] = json!("done");
    finished["background"] = json!(false);
    for i in 0..crate::manifest::KEEP_FINISHED {
        let key = format!("finished{i}");
        finished["id"] = json!(key);
        host.put_row(&key, finished.clone());
    }
    host.fail_kv_delete(Some("prune failed"));
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["error"], "prune failed");
    assert!(host.pending_ensures().get(&id).is_none());
    pause.resume.notify_one();
    tokio::task::yield_now().await;
    assert_eq!(host.compute_ensure_calls(), 0);
    assert!(host.started().is_empty());
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_insert_cleans_up_admission_without_launching() {
    use crate::host::Host;

    for (topic, payload) in [
        (AGENT_CANCEL_REQUESTED, json!({ "session_id": "s1" })),
        (TOPIC_SESSION_CLOSED, json!({ "closed": ["s1"] })),
    ] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        let insert = host.pause_next("kv_put");
        let run = tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({ "command": "echo must-not-run" }),
        );
        let cancel = async {
            insert.entered.notified().await;
            host.pause_next("ensure");
            tokio::join!(biased; on_event(host.as_ref(), topic, payload), async {
                insert.resume.notify_one();
            });
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, cancel) })
                .await
                .unwrap();
        assert_eq!(result.output, "Command cancelled.");
        let id = only_job(&host).await;
        assert!(host.pending_ensures().get(&id).is_none());
        assert_eq!(host.compute_ensure_calls(), 0);
        assert!(host.started().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_during_sandbox_readiness_still_runs_the_command() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_next("ensure");
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90" }),
    );
    let before = tokio::time::Instant::now();
    let message = async {
        pause.entered.notified().await;
        host.set_interrupt("Your parent root");
    };
    let (result, ()) = tokio::join!(run, message);
    assert!(before.elapsed().as_secs() < 30);
    assert!(
        result
            .output
            .contains("Your parent root sent you a message")
    );
    assert!(result.output.contains("launching in the background"));
    assert!(host.started().is_empty());
    let id = only_job(&host).await;
    assert_eq!(host.row(&id)["state"], "launching");
    pause.resume.notify_one();
    assert_runs_to_completion(&host, &id).await;
}

#[tokio::test(start_paused = true)]
async fn a_command_that_exits_at_once_after_the_handoff_reports_its_result() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "true" })).await;
    host.finish_on_start(3, "quick\n");
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["exit_code"], 3);
    assert!(host.row(&id)["cause"].is_null());
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0]["text"].as_str().unwrap().contains("exit 3"));
}

#[tokio::test(start_paused = true)]
async fn a_launch_that_fails_after_the_handoff_reports_why() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "true" })).await;
    host.refuse_sandbox_launch();
    poll(&host, &id).await;
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "launch");
    assert!(host.started().is_empty());
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("did not start"));
    assert!(text.contains("sandbox refused the launch"));
    assert!(!text.contains("not submitted"));
}

#[tokio::test(start_paused = true)]
async fn a_start_error_after_the_handoff_ends_the_job_and_wakes() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "true" })).await;
    host.fail_sandbox_launch_start();
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "stopping");
    assert_eq!(host.row(&id)["cause"], "launch");
    assert!(host.notices().is_empty());
    host.advance(LAUNCH_WINDOW_MS + LAUNCH_CLOCK_SKEW_MS + 1);
    poll(&host, &id).await;
    assert_ne!(host.row(&id)["state"], "stopping");
    assert_eq!(host.row(&id)["cause"], "launch");
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("did not start"));
    assert!(text.contains("could not start the detached shell runner"));
}

#[tokio::test(start_paused = true)]
async fn cancelling_while_launching_submits_nothing() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "sleep 90" })).await;
    let cancel = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": id }),
    )
    .await;
    assert!(cancel.ok);
    poll(&host, &id).await;
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "cancelled");
    assert!(host.started().is_empty());
    assert!(host.kills().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_turn_cancel_does_not_stop_a_handed_off_launch() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "sleep 90" })).await;
    on_event(
        host.as_ref(),
        AGENT_CANCEL_REQUESTED,
        json!({ "session_id": "s1" }),
    )
    .await;
    assert_runs_to_completion(&host, &id).await;
}

#[tokio::test(start_paused = true)]
async fn closing_the_session_while_launching_submits_nothing() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "sleep 90" })).await;
    host.mark_closed("s1");
    on_event(
        host.as_ref(),
        TOPIC_SESSION_CLOSED,
        json!({ "closed": ["s1"] }),
    )
    .await;
    poll(&host, &id).await;
    poll(&host, &id).await;
    assert!(host.started().is_empty());
    assert_eq!(host.row_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_timeout_applies_while_launching() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(
        &state,
        &host,
        json!({ "command": "sleep 90", "timeout_ms": 40_000 }),
    )
    .await;
    host.advance(45_000);
    poll(&host, &id).await;
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "timeout");
    assert!(host.started().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_timeout_applies_while_resumed_readiness_is_pending() {
    let (state, host) = rig();
    let (id, _pause) = handed_off_at_the_deadline_paused(
        &state,
        &host,
        json!({ "command": "sleep 90", "timeout_ms": 40_000 }),
    )
    .await;
    host.advance(5_000);
    let resumed = tokio::time::timeout(std::time::Duration::from_secs(120), poll(&host, &id)).await;
    assert!(resumed.is_ok());
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "timeout");
    assert!(host.started().is_empty());
}

#[cfg(feature = "native")]
#[tokio::test(start_paused = true)]
async fn a_gate_held_across_the_timeout_after_readiness_never_submits() {
    use crate::host::Host;
    let (state, host) = rig();
    let (id, pause) = handed_off_at_the_deadline_paused(
        &state,
        &host,
        json!({ "command": "sleep 90", "timeout_ms": 40_000 }),
    )
    .await;
    host.advance(5_000);
    let resumed = poll(&host, &id);
    let hold = async {
        let guard = host.gate().hold().await;
        pause.resume.notify_one();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        host.advance(40_000);
        drop(guard);
    };
    let joined = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        tokio::join!(resumed, hold)
    })
    .await;
    assert!(joined.is_ok());
    poll(&host, &id).await;
    assert!(host.started().is_empty());
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "timeout");
}

#[tokio::test(start_paused = true)]
async fn readiness_after_the_timeout_never_submits() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(
        &state,
        &host,
        json!({ "command": "sleep 90", "timeout_ms": 40_000 }),
    )
    .await;
    host.advance(45_000);
    poll(&host, &id).await;
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["cause"], "timeout");
    assert!(host.started().is_empty());
}

#[tokio::test(start_paused = true)]
async fn readiness_slower_than_the_launch_window_still_runs_the_command() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "sleep 90" })).await;
    host.advance(70_000);
    assert_runs_to_completion(&host, &id).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_launch_clear_on_restart_is_not_scheduled_for_resume() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "sleep 90" })).await;
    let timers = host.timers().len();
    host.fail_kv_put(Some("write failed"));
    mounted(host.as_ref()).await;
    assert_eq!(host.timers().len(), timers);
    host.fail_kv_put(None);
    assert!(!host.row(&id)["launch"].is_null());
    mounted(host.as_ref()).await;
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["cause"], "not_submitted");
    assert!(host.started().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_restart_marks_an_unsubmitted_launch_not_submitted() {
    let (state, host) = rig();
    let id = handed_off_at_the_deadline(&state, &host, json!({ "command": "sleep 90" })).await;
    mounted(host.as_ref()).await;
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "not_submitted");
    assert!(host.started().is_empty());
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0]["text"]
            .as_str()
            .unwrap()
            .contains("not submitted")
    );
}

#[tokio::test(start_paused = true)]
async fn lost_workspace_paused_across_message_handoff_never_launches_on_fresh_do() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.queue_compute_ensure_error(Some(crate::host::HostError::new(
        "workspace_lost_unexpectedly",
        "container stopped without a committed workspace snapshot",
    )));
    let pause = host.pause_ensure_response();
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo must-not-run" }),
    );
    let message = async {
        pause.entered.notified().await;
        assert_eq!(host.compute_ensure_calls(), 1);
        host.set_interrupt("Your parent root");
    };
    let (result, ()) = tokio::join!(run, message);
    assert!(result.output.contains("launching in the background"));
    let id = only_job(&host).await;

    pause.resume.notify_one();
    poll(&host, &id).await;
    poll(&host, &id).await;

    assert_eq!(host.compute_ensure_calls(), 1);
    assert_eq!(host.compute_clear_calls(), 0);
    assert!(host.started().is_empty());
    assert_eq!(host.row(&id)["state"], "failed");
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("compute workspace was lost"));
    assert!(text.contains("Uncommitted work in compute is gone"));

    host.advance(1_000);
    host.finish_on_start(0, "fresh-retry-ok\n");
    let retry = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo retry-ok" }),
    )
    .await;
    assert!(retry.ok);
    assert!(retry.output.contains("fresh-retry-ok"));
    assert_eq!(host.compute_ensure_calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn cancelled_session_aborts_pending_ensure() {
    let (state, host) = rig();
    let (_id, pause) = handed_off_at_the_deadline_paused(
        &state,
        &host,
        json!({ "command": "sleep 90" }),
    )
    .await;
    on_event(host.as_ref(), TOPIC_SESSION_CLOSED, json!({ "closed": ["s1"] })).await;
    pause.resume.notify_one();
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    assert_eq!(host.compute_ensure_calls(), 0);
    assert!(host.compute_ready_events().is_empty());
}

#[tokio::test(start_paused = true)]
async fn handoff_while_claim_launch_waits_for_gate_preserves_healthy_ensure() {
    use crate::host::Host;
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let pause = host.pause_ensure_response();
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 90" }),
    );
    let interrupt = async {
        pause.entered.notified().await;
        let guard = host.gate().hold().await;
        pause.resume.notify_one();
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        host.set_interrupt("Your parent root");
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        drop(guard);
    };
    let (result, ()) = tokio::join!(run, interrupt);
    assert!(result.output.contains("launching in the background"));
    let id = only_job(&host).await;
    assert_eq!(host.compute_ensure_calls(), 1);
    assert_runs_to_completion(&host, &id).await;
    assert_eq!(host.compute_ensure_calls(), 1);
}

async fn handoff_during_claim(method: &'static str) -> (Arc<MockHost>, String) {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    let ensure = host.pause_ensure_response();
    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo ready" }),
    );
    let interrupt = async {
        ensure.entered.notified().await;
        let claim = host.pause_next(method);
        ensure.resume.notify_one();
        claim.entered.notified().await;
        host.set_interrupt("Your parent root");
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, interrupt)
    })
    .await
    .unwrap();
    assert!(result.output.contains("launching in the background"));
    assert!(host.started().is_empty());
    let id = only_job(&host).await;
    (host, id)
}

#[tokio::test(start_paused = true)]
async fn handoff_during_claim_read_preserves_confirmed_admission() {
    let (host, id) = handoff_during_claim("kv_get").await;
    assert_runs_to_completion(&host, &id).await;
    assert_eq!(host.compute_ensure_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn handoff_during_claim_write_does_not_retry_an_indeterminate_claim() {
    let (host, id) = handoff_during_claim("kv_put").await;
    poll(&host, &id).await;
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert!(host.started().is_empty());
    assert_eq!(host.compute_ensure_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn concurrent_resumers_cannot_replay_an_interrupted_claim_write() {
    let (state, host) = rig();
    let (id, ensure) =
        handed_off_at_the_deadline_paused(&state, &host, json!({ "command": "echo must-not-run" }))
            .await;
    let write = host.pause_next("kv_put");
    let mut first = Box::pin(poll(&host, &id));
    let mut second = Box::pin(poll(&host, &id));
    tokio::select! {
        biased;
        () = &mut first => panic!("first poll returned before readiness"),
        () = &mut second => panic!("second poll returned before readiness"),
        () = std::future::ready(()) => {}
    }
    ensure.resume.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            () = &mut first => panic!("first poll returned before the claim write"),
            () = write.entered.notified() => {}
        }
    })
    .await
    .unwrap();
    drop(first);
    second.await;
    assert_eq!(host.row(&id)["state"], "failed");
    assert!(host.started().is_empty());
    assert_eq!(host.compute_ensure_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn resumed_launch_without_pending_ensure_fails_closed() {
    use crate::host::Host;
    let (state, host) = rig();
    let (id, pause) = handed_off_at_the_deadline_paused(
        &state,
        &host,
        json!({ "command": "echo unknown-admission" }),
    )
    .await;
    host.pending_ensures().remove(&id);
    pause.resume.notify_one();
    tokio::task::yield_now().await;

    poll(&host, &id).await;
    poll(&host, &id).await;

    assert_eq!(host.compute_ensure_calls(), 0);
    assert!(host.started().is_empty());
    assert_eq!(host.row(&id)["state"], "failed");
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0]["text"]
            .as_str()
            .unwrap()
            .contains("interrupted before confirmation")
    );
}
