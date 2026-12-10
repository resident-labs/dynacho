use serde_json::json;

use crate::tests::mock_host::{rig, tool};

fn args() -> serde_json::Value {
    json!({ "command": "make all", "description": "build it" })
}

fn text(who: &str, id: &str) -> String {
    format!(
        "[job {id}] {who} sent you a message, so this command moved to the background, where it keeps running. job output reads its new output, and its completion is delivered to this session where delivery is possible."
    )
}

#[tokio::test]
async fn a_message_from_the_owner_a_parent_or_an_ancestor_moves_the_job_at_once() {
    let cases = ["The owner", "Your parent lead", "root, above you,"];
    for who in cases {
        let (state, host) = rig();
        host.interrupt_after_launch(who);
        let res = tool((&state, &host), "s1", "run_command", args()).await;
        let id = host.started()[0].clone();
        assert!(res.ok, "{who}");
        assert_eq!(res.output, text(who, &id), "{who}");
        assert_eq!(host.row(&id)["background"], true);
        assert_eq!(host.row(&id)["state"], "running");
        let timers = host.timers();
        assert_eq!(timers.len(), 1);
        assert_eq!(timers[0]["input"]["delay_ms"], 2_000);
        assert!(!host.shells().iter().any(|c| c.starts_with("timeout ")));
    }
}

#[tokio::test]
async fn without_a_message_the_wait_lasts_the_full_30_seconds() {
    let (state, host) = rig();
    let before = crate::host::Host::now_ms(host.as_ref());
    let res = tool((&state, &host), "s1", "run_command", args()).await;
    let waited = crate::host::Host::now_ms(host.as_ref()) - before;
    assert_eq!(waited, 30_000);
    assert!(
        res.output
            .contains("moved to the background, where it keeps running")
    );
    assert!(!res.output.contains("sent you a message"));
}

#[tokio::test]
async fn a_background_job_is_not_touched_by_a_later_message() {
    let (state, host) = rig();
    tool((&state, &host), "s1", "run_command", args()).await;
    let first = host.started()[0].clone();
    host.interrupt_after_launch("The owner");
    let second = tool((&state, &host), "s1", "run_command", args()).await;
    assert!(second.output.contains("sent you a message"));
    assert_eq!(host.row(&first)["state"], "running");
    assert_eq!(host.row(&first)["background"], true);
    assert!(host.kills().is_empty());
}

#[tokio::test]
async fn one_message_backgrounds_the_running_call_and_later_calls_run_normally() {
    let (state, host) = rig();
    host.interrupt_after_launch("The owner");
    let first = tool((&state, &host), "s1", "run_command", args()).await;
    let id = host.started()[0].clone();
    assert_eq!(first.output, text("The owner", &id));
    assert_eq!(host.row(&id)["background"], true);
    for _ in 0..2 {
        host.advance(1);
        let later = tool((&state, &host), "s1", "run_command", args()).await;
        assert!(
            later
                .output
                .contains("moved to the background, where it keeps running"),
            "{}",
            later.output
        );
        assert!(
            !later.output.contains("sent you a message"),
            "{}",
            later.output
        );
    }
}

#[tokio::test(start_paused = true)]
async fn both_running_calls_step_aside_when_one_message_arrives() {
    let (state, host) = rig();
    let first_pause = host.pause_next("setsid");
    let (first, second) = tokio::join!(
        tool((&state, &host), "s1", "run_command", args()),
        async {
            first_pause.entered.notified().await;
            let second_pause = host.pause_next("setsid");
            let mut second = std::pin::pin!(tool((&state, &host), "s1", "run_command", args()));
            tokio::select! {
                () = second_pause.entered.notified() => {}
                _ = &mut second => panic!("the second call did not wait for the message"),
            }
            host.set_interrupt("The owner");
            second_pause.resume.notify_one();
            first_pause.resume.notify_one();
            second.await
        }
    );
    let started = host.started();
    assert_eq!(started.len(), 2);
    for id in &started {
        assert_eq!(host.row(id)["background"], true, "{id}");
    }
    assert!(
        first.output.contains("The owner sent you a message"),
        "{}",
        first.output
    );
    assert!(
        second.output.contains("The owner sent you a message"),
        "{}",
        second.output
    );
}

#[tokio::test]
async fn a_completed_foreground_launch_returns_exit_and_output_inline() {
    let (state, host) = rig();
    host.finish_on_start(0, "hi");
    let result = tool((&state, &host), "s1", "run_command", args()).await;
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.output, "hi");
    assert_eq!(result.backend_used.as_deref(), Some("sandbox"));
    assert_eq!(host.shells().len(), 1);
}
