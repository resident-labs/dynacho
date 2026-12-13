use serde_json::{Value, json};

use crate::api::on_event;
use crate::manifest::{TOPIC_POLL, TOPIC_SESSION_CLOSED};
use crate::state::JobsState;
use crate::tests::activity::event;
use crate::tests::mock_host::{MockHost, rig, tool};
use crate::tools::mounted;
use std::sync::Arc;

async fn slow(state: &JobsState, host: &Arc<MockHost>, session: &str) -> String {
    let args = json!({ "command": "make all", "description": "build it" });
    tool((state, host), session, "run_command", args).await;
    host.started().last().unwrap().clone()
}

async fn poll(host: &Arc<MockHost>, id: &str) {
    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
}

async fn status(state: &JobsState, host: &Arc<MockHost>, id: &str) -> String {
    let result = tool(
        (state, host),
        "s1",
        "job",
        json!({"action": "status", "id": id}),
    )
    .await;
    assert!(result.ok);
    result.output
}

async fn poll_closed_job_to_completion(host: &Arc<MockHost>, id: &str, remaining: usize) {
    assert_eq!(host.row(id)["state"], "stopping");
    poll(host, id).await;
    assert_eq!(host.row(id)["state"], "stopping");
    poll(host, id).await;
    assert_eq!(host.row_count(), remaining);
}

async fn assert_stopped(host: &Arc<MockHost>, id: &str) {
    poll(host, id).await;
    assert_eq!(host.row(id)["state"], "stopping");
    poll(host, id).await;
    assert_eq!(host.row(id)["state"], "stopping");
    poll(host, id).await;
}

fn delays(host: &Arc<MockHost>) -> Vec<Value> {
    host.timers()
        .iter()
        .map(|t| t["input"]["delay_ms"].clone())
        .collect()
}

#[tokio::test]
async fn a_poll_that_finds_the_exit_file_wakes_the_session_once() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    assert_eq!(host.job_holder(&id).as_deref(), Some("s1"));
    host.advance(2_000);
    host.finish_job(&id, 0, "built\n");
    host.advance(60_000);
    poll(&host, &id).await;
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["session_id"], "s1");
    assert_eq!(notices[0]["kind"], "job");
    assert_eq!(notices[0]["wake"], true);
    assert_eq!(notices[0]["immediate"], true);
    assert_eq!(notices[0]["dedupe_key"], id);
    assert_eq!(
        notices[0]["job_completion"],
        json!({"id": id, "status": "finished"})
    );
    assert!(notices[0].get("room_id").is_none());
    assert_eq!(notices[0]["woken_at_post"], false);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!("job {id} ended, exit 0, 32s: build it\n")),
        "{text}"
    );
    assert!(text.contains("built\n"));
    assert_eq!(
        status(&state, &host, &id).await,
        format!("job {id} done, exit 0, 32s: make all\nbuilt\n")
    );
    assert!(host.space_probe_cwds().is_empty());
    assert!(text.ends_with(&format!("full output: /tmp/dyna-jobs/{id}/out")));
    assert_eq!(host.row(&id)["state"], "done");
    assert_eq!(host.row(&id)["woken"], true);
    assert_eq!(host.job_holder(&id).as_deref(), Some("s1"));
    poll(&host, &id).await;
    assert_eq!(host.notices().len(), 1);
    assert_eq!(
        host.activity_calls(),
        [event("s1", format!("Job {id} moved to the background"))]
    );
}

#[tokio::test]
async fn a_poll_before_the_end_keeps_a_steady_two_second_cadence() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    for _ in 0..5 {
        poll(&host, &id).await;
    }
    assert_eq!(delays(&host), [2_000, 2_000, 2_000, 2_000, 2_000, 2_000]);
    assert!(host.notices().is_empty());
}

#[tokio::test]
async fn a_failed_post_leaves_the_row_for_a_retry() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    host.finish_job(&id, 1, "oops\n");
    host.fail_notices(1);
    poll(&host, &id).await;
    assert!(host.notices().is_empty());
    assert_eq!(host.row(&id)["woken"], false);
    assert_eq!(delays(&host).last().unwrap(), 10_000);
    poll(&host, &id).await;
    assert_eq!(host.notices().len(), 1);
    assert_eq!(host.row(&id)["woken"], true);
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .contains("exit 1")
    );
    assert_eq!(
        host.activity_calls(),
        [event("s1", format!("Job {id} moved to the background"))]
    );
}

#[tokio::test]
async fn a_timeout_kills_the_job_and_wakes_the_session() {
    let (state, host) = rig();
    let args = json!({ "command": "sleep 900", "description": "wait", "timeout_ms": 60_000 });
    tool((&state, &host), "s1", "run_command", args).await;
    let id = host.started()[0].clone();
    host.advance(31_000);
    assert_stopped(&host, &id).await;
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "timeout");
    assert_eq!(
        host.activity_calls().last(),
        Some(&event("s1", format!("Job {id} moved to the background")))
    );
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0]["text"].as_str().unwrap().starts_with(&format!(
        "job {id} stopped by its timeout after 1m 1s: wait\n"
    )));
    assert_eq!(
        status(&state, &host, &id).await,
        format!("job {id} timed out after 1m 1s: sleep 900\n")
    );
}

const FINAL_PROBE_NOTE: &str = "The job process group was already gone or could not be verified; no signal was sent by the final probe.";

#[tokio::test]
async fn a_timeout_with_an_unverified_group_preserves_the_cause_and_elapsed_time() {
    let (state, host) = rig();
    let args = json!({ "command": "sleep 900", "description": "wait", "timeout_ms": 120_000 });
    tool((&state, &host), "s1", "run_command", args).await;
    let id = host.started()[0].clone();
    host.advance(92_870);
    poll(&host, &id).await;
    host.mark_group_reused(&id);
    poll(&host, &id).await;
    assert!(host.kills().is_empty());
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!(
                "job {id} timed out after 2m 2s: wait. {FINAL_PROBE_NOTE}\n"
            ))
    );
    assert_eq!(
        status(&state, &host, &id).await,
        format!("job {id} timed out after 2m 2s: sleep 900\n{FINAL_PROBE_NOTE}\n")
    );
}

async fn cancel_after_invalid_exit(record: &str) -> (Arc<MockHost>, String) {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    assert_eq!(host.job_holder(&id).as_deref(), Some("s1"));
    host.lose(&id);
    host.write_exit_record(&id, record);
    let result = tool(
        (&state, &host),
        "s1",
        "job",
        json!({"action": "cancel", "id": id}),
    )
    .await;
    assert!(result.ok);
    assert_eq!(host.row(&id)["state"], "stopping");
    (host, id)
}

async fn assert_cancelled_once(host: &Arc<MockHost>, id: &str) {
    assert_eq!(host.row(id)["state"], "cancelled");
    assert!(host.kills().is_empty());
    assert_eq!(host.notices().len(), 1);
    assert_eq!(
        host.notices()[0]["job_completion"],
        json!({"id": id, "status": "cancelled"})
    );
    poll(host, id).await;
    assert_eq!(host.notices().len(), 1);
    assert_eq!(
        host.activity_calls(),
        [event("s1", format!("Job {id} moved to the background"))]
    );
}

#[tokio::test]
async fn cancellation_settles_without_waiting_on_a_reused_group() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    host.mark_group_reused(&id);
    let res = tool(
        (&state, &host),
        "s1",
        "job",
        json!({"action": "cancel", "id": id}),
    )
    .await;
    assert!(res.ok);
    let timer_count = host.timers().len();
    poll(&host, &id).await;
    assert_cancelled_once(&host, &id).await;
    assert_eq!(host.timers().len(), timer_count);
    assert!(
        host.notices()[0]["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!(
                "job {id} cancellation requested, 30s elapsed: build it. {FINAL_PROBE_NOTE}\n"
            ))
    );
    assert_eq!(
        status(&state, &host, &id).await,
        format!("job {id} cancellation requested, 30s elapsed: make all\n{FINAL_PROBE_NOTE}\n")
    );
}

#[tokio::test]
async fn invalid_exit_record_does_not_keep_a_dead_job_stopping_on_tick() {
    let (host, id) = cancel_after_invalid_exit("").await;
    poll(&host, &id).await;
    assert_cancelled_once(&host, &id).await;
}

#[tokio::test]
async fn invalid_exit_record_does_not_keep_a_dead_job_stopping_on_mount() {
    let (host, id) = cancel_after_invalid_exit("corrupt\n").await;
    let before = host.timers().len();
    mounted(host.as_ref()).await;
    let timers = host.timers();
    let timer = &timers[before];
    assert_eq!(timer["input"]["delay_ms"], 0);
    assert_eq!(timer["input"]["payload"]["job_id"], id);
    on_event(host.as_ref(), TOPIC_POLL, timer["input"]["payload"].clone()).await;
    assert_cancelled_once(&host, &id).await;
}

#[tokio::test]
async fn a_recovered_row_whose_process_is_gone_becomes_lost_and_wakes_once() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    host.write_out(&id, "partial\n");
    host.lose(&id);
    host.write_exit_record(&id, "");
    mounted(host.as_ref()).await;
    assert!(host.notices().is_empty());
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "lost");
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!(
            "job {id} lost: the process is gone; output so far:\npartial\n"
        )),
        "{text}"
    );
    mounted(host.as_ref()).await;
    assert_eq!(host.notices().len(), 1);
    assert_eq!(
        host.activity_calls(),
        [event("s1", format!("Job {id} moved to the background"))]
    );
}

#[tokio::test]
async fn mount_wakes_for_a_job_that_ended_meanwhile_and_adopts_a_foreground_row() {
    let (state, host) = rig();
    let ended = slow(&state, &host, "s1").await;
    host.finish_job(&ended, 0, "ok\n");
    let waiting = slow(&state, &host, "s1").await;
    let mut row = host.row(&waiting);
    row["background"] = json!(false);
    host.put_row(&waiting, row);
    mounted(host.as_ref()).await;
    assert!(host.notices().is_empty());
    poll(&host, &ended).await;
    assert_eq!(host.notices().len(), 1);
    assert_eq!(host.row(&waiting)["background"], true);
    assert_eq!(host.row(&waiting)["state"], "running");
    assert!(delays(&host).len() >= 3);
}

#[tokio::test]
async fn a_closed_session_cancels_its_jobs_and_never_wakes() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    host.mark_closed("s1");
    on_event(
        host.as_ref(),
        TOPIC_SESSION_CLOSED,
        json!({ "room_id": "room1", "closed": ["s1"] }),
    )
    .await;
    assert!(host.kills().is_empty());
    poll_closed_job_to_completion(&host, &id, 0).await;
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.removed(), [format!("/tmp/dyna-jobs/{id}")]);
    assert!(host.notices().is_empty());
}

#[tokio::test]
async fn every_timer_poll_turns_a_dead_waiter_into_lost_and_wakes() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    host.lose(&id);
    poll(&host, &id).await;
    assert_eq!(host.row(&id)["state"], "lost");
    assert_eq!(host.notices().len(), 1);
    poll(&host, &id).await;
    assert_eq!(host.notices().len(), 1);
}

#[tokio::test]
async fn a_poll_never_runs_later_than_the_timeout() {
    let (state, host) = rig();
    let args = json!({ "command": "sleep 900", "description": "wait", "timeout_ms": 31_000 });
    tool((&state, &host), "s1", "run_command", args).await;
    let id = host.started()[0].clone();
    assert_eq!(delays(&host), [1_000]);
    host.advance(500);
    poll(&host, &id).await;
    assert_eq!(delays(&host).last().unwrap(), 500);
    host.advance(500);
    assert_stopped(&host, &id).await;
    assert_eq!(host.row(&id)["cause"], "timeout");
    assert_eq!(host.notices().len(), 1);
}

#[tokio::test]
async fn a_shell_error_while_waiting_moves_the_job_to_the_background() {
    let (state, host) = rig();
    host.fail_exit_checks();
    let args = json!({ "command": "make all", "description": "build it" });
    let res = tool((&state, &host), "s1", "run_command", args).await;
    let id = host.started()[0].clone();
    assert!(res.ok);
    assert!(
        res.output
            .starts_with(&format!("[job {id}] moved to the background"))
    );
    assert_eq!(host.row(&id)["background"], true);
    assert_eq!(delays(&host), [2_000]);
}

#[tokio::test]
async fn closing_a_session_deletes_terminal_rows_without_deleting_stopping_rows() {
    let (state, host) = rig();
    let running = slow(&state, &host, "s1").await;
    let other = slow(&state, &host, "s2").await;
    host.finish_on_start(0, "");
    let fast = json!({ "command": "true" });
    tool((&state, &host), "s1", "run_command", fast).await;
    let finished = host.started()[2].clone();
    assert_eq!(host.row_count(), 3);
    host.mark_closed("s1");
    let closed = json!({ "room_id": "room1", "closed": ["s1"] });
    on_event(host.as_ref(), TOPIC_SESSION_CLOSED, closed).await;
    assert_eq!(host.row_count(), 2);
    assert_eq!(host.row(&other)["state"], "running");
    assert_eq!(host.job_holder(&other).as_deref(), Some("s2"));
    assert_eq!(host.removed(), [format!("/tmp/dyna-jobs/{finished}")]);
    poll_closed_job_to_completion(&host, &running, 1).await;
    assert_eq!(host.kills().len(), 1);
}

#[tokio::test]
async fn close_suppresses_the_wake_for_a_background_timeout_already_stopping() {
    let (state, host) = rig();
    let args = json!({ "command": "sleep 900", "timeout_ms": 31_000 });
    tool((&state, &host), "s1", "run_command", args).await;
    let id = &host.started()[0];
    host.advance(1_000);
    poll(&host, id).await;
    assert_eq!(host.row(id)["state"], "stopping");
    assert_eq!(host.row(id)["background"], true);
    host.mark_closed("s1");
    on_event(
        host.as_ref(),
        TOPIC_SESSION_CLOSED,
        json!({ "closed": ["s1"] }),
    )
    .await;
    poll_closed_job_to_completion(&host, id, 0).await;
    assert!(host.notices().is_empty());
}

#[tokio::test]
async fn natural_completion_wakes_without_a_room_wait_or_responsibilities() {
    let (state, host) = rig();
    host.without_room_waits();
    let id = slow(&state, &host, "s1").await;
    assert_eq!(host.job_holder(&id), None);
    host.finish_job(&id, 0, "built");
    poll(&host, &id).await;
    assert_eq!(host.notices().len(), 1);
    assert_eq!(host.notices()[0]["job_completion"]["status"], "finished");
}

#[tokio::test]
async fn cancel_and_natural_exit_each_deliver_only_when_they_win() {
    let (state, host) = rig();
    for cancel_wins in [true, false] {
        let id = slow(&state, &host, "s1").await;
        host.finish_job(&id, 0, "built");
        let pause = host.pause_next("kill -0");
        let racing = async {
            pause.entered.notified().await;
            if !cancel_wins {
                poll(&host, &id).await;
                assert_eq!(host.row(&id)["state"], "done");
            }
            let result = tool(
                (&state, &host),
                "s1",
                "job",
                json!({"action": "cancel", "id": id}),
            )
            .await;
            assert_eq!(result.ok, cancel_wins);
            if cancel_wins {
                assert_eq!(host.row(&id)["state"], "stopping");
                assert_eq!(result.output, format!("job {id}: stop requested"));
            }
            pause.resume.notify_one();
        };
        tokio::join!(poll(&host, &id), racing);
        poll(&host, &id).await;
        poll(&host, &id).await;
        let notices = host.notices();
        let notices: Vec<_> = notices
            .iter()
            .filter(|notice| notice["dedupe_key"] == id)
            .collect();
        let status = if cancel_wins { "cancelled" } else { "finished" };
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0]["job_completion"],
            json!({"id": id, "status": status})
        );
        assert_eq!(host.job_holder(&id).as_deref(), Some("s1"));
    }
}

async fn disk_notice(lost: bool, space: Option<u64>) -> (String, Vec<String>) {
    let (state, host) = rig();
    host.set_free_space_kib(space);
    let id = slow(&state, &host, "s1").await;
    if lost {
        host.write_out(&id, "last build output\n");
        host.lose(&id);
    } else {
        host.finish_job(&id, 17, "last build output\n");
    }
    poll(&host, &id).await;
    poll(&host, &id).await;
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    (
        notices[0]["text"].as_str().unwrap().to_owned(),
        host.space_probe_cwds(),
    )
}

#[tokio::test]
async fn failed_job_notice_keeps_status_and_tail_and_reports_measurable_space() {
    for space in [Some(4096), None] {
        let (text, probes) = disk_notice(false, space).await;
        assert!(text.contains("ended, exit 17,"));
        assert_space_notice(&text, &probes, space);
    }
}

#[tokio::test]
async fn lost_job_notice_keeps_status_and_tail_and_reports_measurable_space() {
    for space in [Some(0), None] {
        let (text, probes) = disk_notice(true, space).await;
        assert!(text.contains("lost: the process is gone"));
        assert_space_notice(&text, &probes, space);
    }
}

#[tokio::test]
async fn sandbox_notice_probes_the_launch_workspace_on_the_original_backend() {
    for cwd in [None, Some("/workspace/project")] {
        let (state, host) = rig();
        host.set_sandbox("box-a");
        host.set_free_space_kib(Some(123));
        tool(
            (&state, &host),
            "s1",
            "run_command",
            json!({"command": "make all", "cwd": cwd}),
        )
        .await;
        let id = &host.started()[0];
        host.finish_job(id, 1, "failed");
        host.set_sandbox("box-b");
        host.set_sandbox_workspace("/new-workspace");
        let before = host.sandbox_calls().len();
        poll(&host, id).await;
        assert_eq!(host.space_probe_cwds(), [cwd.unwrap_or("/workspace")]);
        assert_eq!(host.sandbox_calls().len() - before, 3);
        assert_eq!(host.sandbox_calls().last().unwrap().0, "service.fake.box-a");
        assert!(
            host.notices()[0]["text"]
                .as_str()
                .unwrap()
                .contains("Workspace free space: 123 KiB")
        );
    }
}

fn assert_space_notice(text: &str, probes: &[String], space: Option<u64>) {
    assert!(text.contains("last build output\n"));
    assert!(text.contains("full output: /tmp/dyna-jobs/"));
    assert_eq!(probes, ["/workspace"]);
    if let Some(kib) = space {
        assert!(
            text.contains(&format!("Workspace free space: {kib} KiB")),
            "{text}"
        );
    } else {
        assert!(!text.contains("Workspace free space"), "{text}");
    }
}
