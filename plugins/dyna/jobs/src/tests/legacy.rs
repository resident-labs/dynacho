use serde_json::{Value, json};

use crate::api::on_event;
use crate::manifest::{TOPIC_POLL, TOPIC_SESSION_CLOSED};
use crate::tests::mock_host::{rig, tool};
use crate::tools::mounted;

fn old_claimed_row_json(
    id: &str,
    state: &str,
    background: bool,
    exit_code: Option<i32>,
    cause: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "session_id": "s1",
        "command": "make legacy",
        "description": "legacy build",
        "started_ms": 900_000,
        "state": state,
        "exit_code": exit_code,
        "dir": format!("/tmp/dyna-jobs/{id}"),
        "background": background,
        "woken": false,
        "timeout_ms": null,
        "cause": cause,
        "ended_ms": exit_code.map(|_| 905_000),
        "read_offset": 12,
        "polls": 3,
        "launch": null,
        "kind": "workspace"
    })
}

fn old_unclaimed_launch_row_json(id: &str) -> Value {
    json!({
        "id": id,
        "session_id": "s1",
        "command": "make queued",
        "description": "queued build",
        "started_ms": 900_000,
        "state": "launching",
        "exit_code": null,
        "dir": null,
        "background": true,
        "woken": false,
        "timeout_ms": null,
        "cause": null,
        "ended_ms": null,
        "read_offset": 0,
        "polls": 0,
        "launch": {
            "require_sandbox": false,
            "cwd": null,
            "script": null
        },
        "kind": "workspace"
    })
}

#[tokio::test]
async fn legacy_claimed_foreground_row_adopts_on_remount_and_wakes_once_after_retry() {
    let (_, host) = rig();
    let id = "jlegacyfg";
    host.put_row(id, old_claimed_row_json(id, "running", false, None, None));
    host.fail_notices(1);

    mounted(host.as_ref()).await;
    assert_eq!(host.row(id)["background"], true);

    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    assert_eq!(host.row(id)["state"], "lost");
    assert_eq!(host.row(id)["woken"], false);
    assert!(host.notices().is_empty());

    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    assert_eq!(host.row(id)["woken"], true);
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["dedupe_key"], id);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!("job {id} lost: legacy build.")),
        "{text}"
    );
    assert!(text.contains("predates sandbox-only execution"), "{text}");
    assert!(!text.contains("full output:"), "{text}");

    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    assert_eq!(host.notices().len(), 1);
    assert!(host.forbidden_local_calls().is_empty());
    assert!(host.sandbox_calls().is_empty());
    assert!(host.kills().is_empty());
}

#[tokio::test]
async fn legacy_claimed_cancellation_respects_room_waiter_without_claiming_confirmed_stop() {
    for has_waiter in [true, false] {
        let (state, host) = rig();
        if !has_waiter {
            host.without_room_waits();
        }
        let id = "jlegacycancel";
        host.put_row(id, old_claimed_row_json(id, "running", false, None, None));
        mounted(host.as_ref()).await;
        let cancel = tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "cancel", "id": id }),
        )
        .await;
        assert!(cancel.ok);
        assert_eq!(cancel.output, format!("job {id}: stop requested"));
        assert_eq!(host.row(id)["state"], "stopping");
        assert_eq!(host.row(id)["cause"], "cancelled");

        on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
        assert_eq!(host.row(id)["state"], "lost");
        assert_eq!(host.row(id)["cause"], "cancelled");
        assert!(host.row(id).get("stop_note").is_none());

        let notices = host.notices();
        assert_eq!(notices.len(), usize::from(has_waiter));
        if has_waiter {
            assert_eq!(
                notices[0]["job_completion"],
                json!({ "id": id, "status": "cancelled" })
            );
            let text = notices[0]["text"].as_str().unwrap();
            assert!(text.contains("lost:"), "{text}");
            assert!(text.contains("predates sandbox-only execution"), "{text}");
            assert!(!text.contains("cancelled:"), "{text}");
        }
        let status = tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "status", "id": id }),
        )
        .await;
        assert!(status.output.contains("predates sandbox-only execution"));
        assert!(host.forbidden_local_calls().is_empty());
        assert!(host.sandbox_calls().is_empty());
        assert!(host.kills().is_empty());
    }
}

#[tokio::test]
async fn legacy_claimed_row_with_closed_owner_deletes_without_wake_or_host_io() {
    let (_, host) = rig();
    let id = "jlegacyclosed";
    host.put_row(id, old_claimed_row_json(id, "running", true, None, None));
    host.mark_closed("s1");
    on_event(
        host.as_ref(),
        TOPIC_SESSION_CLOSED,
        json!({ "closed": ["s1"] }),
    )
    .await;
    assert_eq!(host.row(id)["state"], "stopping");
    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    assert_eq!(host.row_count(), 0);
    assert!(host.notices().is_empty());
    assert!(host.removed().is_empty());
    assert!(host.kills().is_empty());
    assert!(host.forbidden_local_calls().is_empty());
    assert!(host.sandbox_calls().is_empty());
}

#[tokio::test]
async fn legacy_terminal_rows_preserve_state_and_refuse_host_output_without_io() {
    for (state_name, code) in [("done", Some(0)), ("failed", Some(2)), ("cancelled", None)] {
        let (state, host) = rig();
        let id = "jlegacyterm";
        host.put_row(id, old_claimed_row_json(id, state_name, true, code, None));
        let status = tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "status", "id": id }),
        )
        .await;
        assert!(status.ok);
        assert!(status.output.contains(state_name), "{}", status.output);
        assert!(
            status
                .output
                .contains("Historical host output is unavailable."),
            "{}",
            status.output
        );
        assert!(
            !status.output.contains("may still be running"),
            "{}",
            status.output
        );

        let output = tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "output", "id": id }),
        )
        .await;
        assert!(!output.ok);
        assert_eq!(output.summary, "error [legacy_local_unsupported]");
        assert_eq!(host.row(id)["read_offset"], 12);
        assert_eq!(host.row(id)["state"], state_name);

        host.mark_closed("s1");
        on_event(
            host.as_ref(),
            TOPIC_SESSION_CLOSED,
            json!({ "closed": ["s1"] }),
        )
        .await;
        assert_eq!(host.row_count(), 0);
        assert!(host.removed().is_empty());
        assert!(host.forbidden_local_calls().is_empty());
        assert!(host.sandbox_calls().is_empty());
    }
}

#[tokio::test]
async fn unclaimed_old_launch_row_deserializes_and_fails_closed_without_legacy_notes() {
    let (state, host) = rig();
    host.clear_sandbox();
    let id = "joldqueued";
    host.put_row(id, old_unclaimed_launch_row_json(id));
    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;
    assert_eq!(host.row(id)["state"], "failed");
    assert_eq!(host.row(id)["cause"], "launch");
    assert!(host.row(id)["dir"].is_null());

    let status = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "status", "id": id }),
    )
    .await;
    assert!(status.ok);
    assert!(!status.output.contains("Historical host output"));
    assert!(!status.output.contains("may still be running"));

    let output = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": id }),
    )
    .await;
    assert!(output.ok);
    assert_eq!(output.output, "no new output\n[the job is failed]");
    assert!(host.forbidden_local_calls().is_empty());
    assert!(host.sandbox_calls().is_empty());
}
