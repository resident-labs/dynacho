use serde_json::json;

use crate::api::on_event;
use crate::manifest::TOPIC_POLL;
use crate::state::JobsState;
use crate::tests::mock_host::{MockHost, rig, tool};
use std::sync::Arc;

async fn slow(state: &JobsState, host: &Arc<MockHost>, session: &str) -> String {
    let args = json!({ "command": "make all", "description": "build it" });
    tool((state, host), session, "run_command", args).await;
    host.started().last().unwrap().clone()
}

#[tokio::test]
async fn status_lists_the_sessions_jobs_and_shows_one_in_full() {
    let (state, host) = rig();
    let first = slow(&state, &host, "s1").await;
    let second = slow(&state, &host, "s1").await;
    slow(&state, &host, "s2").await;
    host.write_out(&first, "line one\n");
    let all = tool((&state, &host), "s1", "job", json!({ "action": "status" })).await;
    assert!(all.ok);
    assert!(all.output.contains(&format!("job {first} running for")));
    assert!(all.output.contains(&format!("job {second} running for")));
    assert_eq!(all.output.matches("make all").count(), 2);
    let one = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "status", "id": first }),
    )
    .await;
    assert!(one.output.contains("line one"));
}

#[tokio::test]
async fn output_returns_only_what_is_new() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    let read = || json!({ "action": "output", "id": id });
    host.write_out(&id, "abc");
    let first = tool((&state, &host), "s1", "job", read()).await;
    assert_eq!(first.output, "abc\n[the job is still running]");
    host.write_out(&id, "abcdef");
    let second = tool((&state, &host), "s1", "job", read()).await;
    assert_eq!(second.output, "def\n[the job is still running]");
    let third = tool((&state, &host), "s1", "job", read()).await;
    assert_eq!(third.output, "no new output\n[the job is still running]");
    assert_eq!(host.row(&id)["read_offset"], 6);
}

#[tokio::test]
async fn cancel_kills_the_process_group_and_sends_no_wake() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    let res = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": id }),
    )
    .await;
    assert!(res.ok);
    assert!(host.kills().is_empty());
    assert_eq!(host.row(&id)["state"], "stopping");
    for _ in 0..2 {
        on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    }
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.row(&id)["state"], "cancelled");
    assert!(host.notices().is_empty());
    let again = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": id }),
    )
    .await;
    assert!(!again.ok);
    assert_eq!(host.kills().len(), 1);
}

#[tokio::test]
async fn a_session_cannot_see_or_cancel_another_sessions_job() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    for action in ["output", "cancel", "status"] {
        let res = tool(
            (&state, &host),
            "s2",
            "job",
            json!({ "action": action, "id": id }),
        )
        .await;
        assert!(!res.ok, "{action}");
        assert!(res.output.contains("no job"), "{action}: {}", res.output);
    }
    assert!(host.kills().is_empty());
    let bad = tool((&state, &host), "s1", "job", json!({ "action": "start" })).await;
    assert!(!bad.ok);
}

#[tokio::test]
async fn a_200_kib_output_is_read_in_pieces_with_every_byte_once_and_in_order() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    let full: String = (0..30_000).map(|n| format!("{n:06}\n")).collect();
    host.write_out(&id, &full);
    let mut got = String::new();
    let mut calls = 0;
    loop {
        let res = tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "output", "id": id }),
        )
        .await;
        assert!(res.ok);
        let chunk = res
            .output
            .strip_suffix("\n[the job is still running]")
            .unwrap();
        if chunk == "no new output" {
            break;
        }
        assert!(chunk.len() <= 45 * 1024, "{}", chunk.len());
        got.push_str(chunk);
        calls += 1;
    }
    assert!(calls >= 5, "{calls}");
    assert_eq!(got, full);
    assert_eq!(host.row(&id)["read_offset"], full.len());
}

#[tokio::test]
async fn status_tails_are_decoded_bytes_not_the_shell_marker() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    host.write_out(&id, &"é".repeat(100_000));
    let one = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "status", "id": id }),
    )
    .await;
    assert!(!one.output.contains("(truncated)"));
    assert!(one.output.ends_with('é'));
}
