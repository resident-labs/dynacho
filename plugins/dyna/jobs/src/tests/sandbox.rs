use nacho_contracts::topics::AGENT_CANCELLED;
use serde_json::json;

use crate::api::on_event;
use crate::host::Host;
use crate::manifest::TOPIC_POLL;
use crate::tests::mock_host::{rig, tool};
use crate::tools::mounted;

#[tokio::test]
async fn sandbox_job_returns_at_thirty_seconds_and_wakes_once_after_restart() {
    let (state, host) = rig();
    host.set_project(None);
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

#[tokio::test]
async fn stopping_a_turn_kills_its_foreground_sandbox_job_but_not_background_jobs() {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    for _ in 0..2 {
        assert!(
            tool(
                (&state, &host),
                "s1",
                "run_command",
                json!({ "command": "sleep 90" })
            )
            .await
            .ok
        );
    }
    let started = host.started();
    let foreground = &started[1];
    let mut job = host.row(foreground);
    job["background"] = json!(false);
    host.put_row(foreground, job);

    on_event(
        host.as_ref(),
        AGENT_CANCELLED,
        json!({ "session_id": "s1" }),
    )
    .await;
    assert_eq!(host.kills(), [host.pgid(foreground)]);
    assert_eq!(host.row(foreground)["state"], "cancelled");
    assert_eq!(host.row(&started[0])["state"], "running");
    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": foreground })).await;
    assert!(host.notices().is_empty());
}
