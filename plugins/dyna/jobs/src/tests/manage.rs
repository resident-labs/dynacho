use serde_json::json;

use crate::api::on_event;
use crate::manifest::{OUTPUT_PAGE_BYTES, TOPIC_POLL};
use crate::state::JobsState;
use crate::tests::mock_host::{MockHost, rig, tool};
use crate::text::output_page;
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
async fn stock_cancel_kills_the_process_group_without_a_wake() {
    let (state, host) = rig();
    host.without_room_waits();
    let id = slow(&state, &host, "s1").await;
    let res = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": id }),
    )
    .await;
    assert!(res.ok);
    assert_eq!(res.output, format!("job {id}: stop requested"));
    assert!(host.kills().is_empty());
    assert_eq!(host.row(&id)["state"], "stopping");
    assert_eq!(host.job_holder(&id), None);
    for _ in 0..2 {
        on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    }
    assert_eq!(host.kills(), [host.pgid(&id)]);
    assert_eq!(host.row(&id)["state"], "cancelled");
    assert!(host.notices().is_empty());
    assert_eq!(
        host.activity_calls(),
        [super::activity::event(
            "s1",
            format!("Job {id} moved to the background")
        )]
    );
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
async fn large_output_is_read_in_pages_with_every_byte_once_and_in_order() {
    let (state, host) = rig();
    let id = slow(&state, &host, "s1").await;
    let full = format!(
        "{}🙂{}",
        "a".repeat(OUTPUT_PAGE_BYTES - 1),
        (0..20_000)
            .map(|n| format!("{n:06}é\n"))
            .collect::<String>()
    );
    host.write_out(&id, &full);
    let mut got = String::new();
    while got.len() < full.len() {
        let res = tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "output", "id": id }),
        )
        .await;
        assert!(res.ok);
        assert!(res.output.len() < 9_000);
        let page = res
            .output
            .strip_suffix("\n[the job is still running]")
            .unwrap();
        let more = page.strip_suffix("\n[more output available; call job output again]");
        let chunk = more.unwrap_or(page);
        assert!(!chunk.is_empty() && chunk.len() <= OUTPUT_PAGE_BYTES);
        got.push_str(chunk);
        assert_eq!(host.row(&id)["read_offset"], got.len());
        assert_eq!(more.is_some(), got.len() < full.len());
    }
    assert_eq!(got, full);
    let exhausted = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert_eq!(
        exhausted.output,
        "no new output\n[the job is still running]"
    );
}

#[test]
fn job_output_page_counts_lossy_replacements_in_its_text_budget() {
    let bytes = [b'a', 0xff, 0xe2, 0x82, b'b'];
    assert_eq!(output_page(&bytes, 6, false), ("a�".to_owned(), 2, true));
    assert_eq!(
        output_page(&bytes[2..], 6, false),
        ("�b".to_owned(), 3, false)
    );
}

#[test]
fn job_output_page_waits_for_the_rest_of_a_character_on_an_active_job() {
    let bytes = "a🙂".as_bytes();
    assert_eq!(
        output_page(&bytes[..4], 8, true),
        ("a".to_owned(), 1, false)
    );
    assert_eq!(
        output_page(&bytes[..4], 8, false),
        ("a�".to_owned(), 4, false)
    );
    assert_eq!(
        output_page(&bytes[1..], 8, true),
        ("🙂".to_owned(), 4, false)
    );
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
