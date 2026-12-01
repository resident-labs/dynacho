use serde_json::json;

use crate::tests::mock_host::{rig, tool};

fn args() -> serde_json::Value {
    json!({ "command": "make all", "description": "build it" })
}

fn text(who: &str, id: &str) -> String {
    format!(
        "[job {id}] {who} sent you a message, so this command moved to the background, where it keeps running. job output reads its new output, and Dyna will wake you when it completes."
    )
}

#[tokio::test]
async fn a_slice_cancelled_by_stop_kills_the_job_and_sends_no_wake() {
    let (state, host) = rig();
    host.cancel_slices(1);
    let res = tool((&state, &host), "s1", "run_command", args()).await;
    assert!(!res.ok);
    assert_eq!(res.output, "Command cancelled.");
    let id = host.started()[0].clone();
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.row(&id)["state"], "cancelled");
    assert!(host.notices().is_empty());
    assert!(host.timers().is_empty());
}

#[tokio::test]
async fn the_wait_runs_in_two_second_slices_that_carry_the_session_id() {
    let (state, host) = rig();
    tool((&state, &host), "s1", "run_command", args()).await;
    let id = host.started()[0].clone();
    let shells = host.shells();
    let sessions = host.sessions();
    let slices: Vec<usize> = (0..shells.len())
        .filter(|at| shells[*at].starts_with("timeout "))
        .collect();
    assert_eq!(slices.len(), 15);
    let first = &shells[slices[0]];
    assert!(first.starts_with("timeout 2 sh -c "));
    assert!(first.ends_with(&format!(" sh '/tmp/dyna-jobs/{id}/exit'")));
    assert!(
        slices
            .iter()
            .all(|at| sessions[*at].as_deref() == Some("s1"))
    );
    assert!(sessions[0].is_none());
    assert_eq!(host.interrupt_calls().len(), 15);
    assert_eq!(host.interrupt_calls()[0], json!({ "session_id": "s1" }));
}

#[tokio::test]
async fn a_message_from_the_owner_a_parent_or_an_ancestor_moves_the_job_at_once() {
    let cases = [
        ("owner", "owner", "The owner"),
        ("parent", "lead", "Your parent lead"),
        ("above", "root", "root, above you,"),
    ];
    for (kind, name, who) in cases {
        let (state, host) = rig();
        host.set_interrupt(kind, name);
        let res = tool((&state, &host), "s1", "run_command", args()).await;
        let id = host.started()[0].clone();
        assert!(res.ok, "{kind}");
        assert_eq!(res.output, text(who, &id), "{kind}");
        assert_eq!(host.row(&id)["background"], true);
        assert_eq!(host.row(&id)["state"], "running");
        let timers = host.timers();
        assert_eq!(timers.len(), 1);
        assert_eq!(timers[0]["input"]["delay_ms"], 30_000);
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
    host.set_interrupt("owner", "owner");
    host.cancel_slices(1);
    let second = tool((&state, &host), "s1", "run_command", args()).await;
    assert!(second.output.contains("sent you a message"));
    assert_eq!(host.row(&first)["state"], "running");
    assert_eq!(host.row(&first)["background"], true);
    assert!(host.kills().is_empty());
}

#[tokio::test]
async fn a_short_timeout_shortens_the_last_slice() {
    let (state, host) = rig();
    let short = json!({ "command": "sleep 900", "description": "wait", "timeout_ms": 5000 });
    tool((&state, &host), "s1", "run_command", short).await;
    let slices: Vec<String> = host
        .shells()
        .into_iter()
        .filter(|c| c.starts_with("timeout "))
        .collect();
    let secs: Vec<&str> = slices.iter().map(|c| &c[8..9]).collect();
    assert_eq!(secs, ["2", "2", "1"]);
}

#[tokio::test]
async fn the_exit_file_is_read_only_after_a_slice_reports_it() {
    let (state, host) = rig();
    tool((&state, &host), "s1", "run_command", args()).await;
    assert!(!host.shells().iter().any(|c| c.starts_with("test -f ")));

    let (state, host) = rig();
    host.finish_on_start(0, "hi");
    tool((&state, &host), "s1", "run_command", args()).await;
    let kinds: Vec<String> = host
        .shells()
        .iter()
        .map(|c| c.split(' ').next().unwrap_or("").to_owned())
        .collect();
    assert_eq!(&kinds[1..3], ["timeout", "test"]);
}
