use serde_json::json;

use crate::tests::mock_host::{rig, tool};

fn echo(command: &str) -> serde_json::Value {
    json!({ "command": command, "description": "say hello" })
}

#[tokio::test]
async fn a_fast_command_returns_inline_with_its_exit_code() {
    let (state, host) = rig();
    host.finish_on_start(0, "hello\n");
    let res = tool((&state, &host), "s1", "run_command", echo("echo hello")).await;
    assert!(res.ok);
    assert_eq!(res.exit_code, Some(0));
    assert_eq!(res.output, "hello\n");
    assert_eq!(res.summary, "say hello");
    let id = host.started()[0].clone();
    assert_eq!(host.row(&id)["state"], "done");
    assert_eq!(host.row(&id)["background"], false);
    assert!(host.notices().is_empty());
    assert!(host.activity_calls().is_empty());
    assert!(host.timers().is_empty());
}

#[tokio::test]
async fn a_failing_command_reports_its_exit_code() {
    let (state, host) = rig();
    host.finish_on_start(2, "bad\n");
    let res = tool((&state, &host), "s1", "run_command", echo("false")).await;
    assert!(!res.ok);
    assert_eq!(res.exit_code, Some(2));
    assert_eq!(host.row(&host.started()[0])["state"], "failed");
}

#[tokio::test]
async fn a_slow_command_moves_to_the_background_after_30_seconds() {
    let (state, host) = rig();
    let before = crate::host::Host::now_ms(host.as_ref());
    let res = tool((&state, &host), "s1", "run_command", echo("sleep 600")).await;
    let waited = crate::host::Host::now_ms(host.as_ref()) - before;
    assert!((30_000..30_500).contains(&waited), "{waited}");
    assert!(res.ok);
    let id = host.started()[0].clone();
    assert_eq!(
        res.output,
        format!(
            "[job {id}] moved to the background, where it keeps running. job output reads its new output, and Dyna will wake you when it completes."
        )
    );
    let row = host.row(&id);
    assert_eq!(row["state"], "running");
    assert_eq!(row["background"], true);
    let timers = host.timers();
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0]["input"]["delay_ms"], 2_000);
    assert_eq!(timers[0]["input"]["payload"]["job_id"], id);
}

#[tokio::test]
async fn long_output_is_cut_to_the_last_8_kib_and_names_the_file() {
    let (state, host) = rig();
    host.finish_on_start(0, &"x".repeat(9000));
    let res = tool((&state, &host), "s1", "run_command", echo("yes")).await;
    let id = host.started()[0].clone();
    let note = format!("[output cut to the last 8 KiB; full output: /tmp/dyna-jobs/{id}/out]\n");
    assert!(res.output.starts_with(&note));
    assert_eq!(res.output.len(), note.len() + 8192);
}

#[tokio::test]
async fn the_command_is_written_as_base64_and_started_detached_in_the_sandbox() {
    let (state, host) = rig();
    host.finish_on_start(0, "");
    let res = tool((&state, &host), "s1", "run_command", echo("echo 'hi'")).await;
    assert_eq!(res.backend_used.as_deref(), Some("sandbox"));
    let start = host.shells()[0].clone();
    assert!(start.contains("printf %s ZWNobyAnaGkn | base64 -d >\"$d/cmd.sh\""));
    assert!(start.contains("setsid sh -c '"));
    assert!(start.contains("mv \"$d/pid.tmp\" \"$d/pid\""));
    assert!(start.contains("shell=$(command -v bash || command -v sh); \"$shell\" \"$d/cmd.sh\";"));
    assert!(start.contains("mv \"$d/exit.tmp\" \"$d/exit\"' sh "));
    assert!(start.contains(">\"$d/out\" 2>&1 </dev/null & }"));
    assert!(start.starts_with("d='/tmp/dyna-jobs/"));
    assert!(host.forbidden_local_calls().is_empty());
}

#[tokio::test]
async fn timeout_ms_stops_a_foreground_command_without_a_wake() {
    let (state, host) = rig();
    let args = json!({ "command": "sleep 600", "description": "wait", "timeout_ms": 5000 });
    let res = tool((&state, &host), "s1", "run_command", args).await;
    assert!(!res.ok);
    assert!(
        res.summary.contains("stopped by its timeout after 5s"),
        "{}",
        res.summary
    );
    let id = host.started()[0].clone();
    assert_eq!(host.row(&id)["state"], "stopping");
    assert!(host.kills().is_empty());
    for _ in 0..2 {
        crate::api::on_event(
            host.as_ref(),
            crate::manifest::TOPIC_POLL,
            json!({ "job_id": id }),
        )
        .await;
    }
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.row(&id)["state"], "failed");
    assert_eq!(host.row(&id)["cause"], "timeout");
    assert!(host.notices().is_empty());
}

#[tokio::test]
async fn a_ninth_running_job_is_refused() {
    let (state, host) = rig();
    for _ in 0..8 {
        let res = tool((&state, &host), "s1", "run_command", echo("sleep 600")).await;
        assert!(res.ok);
    }
    let res = tool((&state, &host), "s1", "run_command", echo("sleep 600")).await;
    assert!(!res.ok);
    assert!(
        res.output.contains("8 jobs are already running"),
        "{}",
        res.output
    );
    assert_eq!(host.started().len(), 8);
    let other = tool((&state, &host), "s2", "run_command", echo("sleep 600")).await;
    assert!(other.ok);
}

#[tokio::test]
async fn only_the_last_20_finished_rows_are_kept() {
    let (state, host) = rig();
    host.finish_on_start(0, "");
    for _ in 0..24 {
        tool((&state, &host), "s1", "run_command", echo("true")).await;
        host.advance(1);
    }
    assert_eq!(host.row_count(), 20);
    let started = host.started();
    let expected: Vec<String> = started[..4]
        .iter()
        .map(|id| format!("/tmp/dyna-jobs/{id}"))
        .collect();
    assert_eq!(host.removed(), expected);
}

#[tokio::test]
async fn unbound_and_local_sessions_fail_closed_without_running_anything() {
    for binding in [None, Some(""), Some("local")] {
        let (state, host) = rig();
        match binding {
            Some(id) => host.set_sandbox(id),
            None => host.clear_sandbox(),
        }
        let res = tool((&state, &host), "s1", "run_command", echo("ls")).await;
        assert!(!res.ok, "{binding:?}");
        assert_eq!(res.summary, "error [sandbox_required]");
        assert_eq!(res.backend_used, None);
        assert!(host.shells().is_empty());
        assert!(host.sandbox_calls().is_empty());
        assert!(host.forbidden_local_calls().is_empty());
        assert!(host.timers().is_empty());
        let jobs = crate::store::session_jobs(host.as_ref(), "s1")
            .await
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, crate::store::JobState::Failed);
        assert_eq!(jobs[0].cause.as_deref(), Some("launch"));
        assert!(jobs[0].dir.is_none());
        assert!(jobs[0].sandbox_service.is_none());
    }
}
