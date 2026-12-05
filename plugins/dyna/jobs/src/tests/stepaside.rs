use nacho_contracts::topics::AGENT_CANCEL_REQUESTED;
use serde_json::json;

use crate::api::on_event;
use crate::tests::mock_host::{rig, tool};

fn args() -> serde_json::Value {
    json!({ "command": "make all", "description": "build it" })
}

fn text(who: &str, id: &str) -> String {
    format!(
        "[job {id}] {who} sent you a message, so this command moved to the background, where it keeps running. job output reads its new output, and Dyna will wake you when it completes."
    )
}

#[tokio::test(start_paused = true)]
async fn turn_cancel_during_foreground_wait_kills_the_job_and_sends_no_wake() {
    let (state, host) = rig();
    let pause = host.pause_next("timeout 30 sh");
    let run = tool((&state, &host), "s1", "run_command", args());
    let cancel = async {
        pause.entered.notified().await;
        on_event(
            host.as_ref(),
            AGENT_CANCEL_REQUESTED,
            json!({ "session_id": "s1" }),
        )
        .await;
    };
    let (res, ()) = tokio::join!(run, cancel);
    assert!(!res.ok);
    assert_eq!(res.output, "Command cancelled.");
    let id = host.started()[0].clone();
    assert_eq!(host.row(&id)["state"], "stopping");
    assert!(host.kills().is_empty());
    for _ in 0..2 {
        on_event(
            host.as_ref(),
            crate::manifest::TOPIC_POLL,
            json!({ "job_id": id }),
        )
        .await;
    }
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.row(&id)["state"], "cancelled");
    assert!(host.notices().is_empty());
    assert!(host.activity_calls().is_empty());
}

#[tokio::test]
async fn the_sandbox_wait_uses_a_single_foreground_slice_with_session_routing() {
    let (state, host) = rig();
    tool((&state, &host), "s1", "run_command", args()).await;
    let id = host.started()[0].clone();
    let shells = host.shells();
    let slices: Vec<&String> = shells
        .iter()
        .filter(|cmd| cmd.starts_with("timeout "))
        .collect();
    assert_eq!(slices.len(), 1);
    assert!(slices[0].starts_with("timeout 30 sh -c "));
    assert!(slices[0].contains(&format!(" sh '/tmp/dyna-jobs/{id}/exit' && cat ")));
    assert_eq!(
        host.sandbox_calls(),
        [
            ("service.fake.box-a".to_owned(), "s1".to_owned()),
            ("service.fake.box-a".to_owned(), "s1".to_owned()),
        ]
    );
    assert_eq!(
        host.interrupt_calls()[0],
        json!({ "session_id": "s1", "since_ms": 1_000_000 })
    );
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
async fn a_background_job_is_not_touched_by_a_later_stop_or_message() {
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
    let (first, second) = tokio::join!(tool((&state, &host), "s1", "run_command", args()), async {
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
    });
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
async fn a_short_timeout_caps_the_sandbox_wait_slice() {
    let (state, host) = rig();
    let short = json!({ "command": "sleep 900", "description": "wait", "timeout_ms": 5000 });
    tool((&state, &host), "s1", "run_command", short).await;
    let slices: Vec<String> = host
        .shells()
        .into_iter()
        .filter(|c| c.starts_with("timeout "))
        .collect();
    assert_eq!(slices.len(), 1);
    assert!(slices[0].starts_with("timeout 5 sh -c "), "{}", slices[0]);
}

#[tokio::test]
async fn a_completed_foreground_slice_returns_exit_and_output_in_one_call() {
    let (state, host) = rig();
    let pause = host.pause_next("timeout 30 sh");
    let run = tool((&state, &host), "s1", "run_command", args());
    let finish = async {
        pause.entered.notified().await;
        host.finish_job(&host.started()[0], 0, "hi");
        pause.resume.notify_one();
    };
    let (result, ()) = tokio::join!(run, finish);
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.output, "hi");
    let calls = host.shells();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].contains(" && cat "));
    assert!(calls[1].contains(" && tail -c "));
}
