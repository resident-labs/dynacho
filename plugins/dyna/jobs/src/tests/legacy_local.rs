use serde_json::{Value, json};

use crate::poll::{poll, reconcile};
use crate::tests::mock_host::{rig, tool};

fn legacy_row(id: &str, state: &str, extra: Value) -> Value {
    let mut row = json!({
        "id": id,
        "session_id": "s1",
        "command": "echo legacy-host-work",
        "description": "legacy host job",
        "started_ms": 990_000,
        "state": state,
        "exit_code": null,
        "dir": format!("/tmp/dyna-jobs/{id}"),
        "background": false,
        "woken": false,
        "timeout_ms": null,
        "cause": null,
        "ended_ms": null,
        "read_offset": 0,
        "polls": 0
    });
    if let (Some(base), Some(patch)) = (row.as_object_mut(), extra.as_object()) {
        for (k, v) in patch {
            base.insert(k.clone(), v.clone());
        }
    }
    row
}

#[tokio::test]
async fn claimed_legacy_foreground_row_adopted_on_remount_settles_to_lost_and_wakes_once() {
    let (_, host) = rig();
    host.put_row("leg1", legacy_row("leg1", "running", json!({})));
    host.fail_notices(1);

    reconcile(host.as_ref()).await.unwrap();
    assert_eq!(host.row("leg1")["background"], true);

    poll(host.as_ref(), "leg1").await.unwrap();
    assert_eq!(host.row("leg1")["state"], "lost");
    assert_eq!(host.row("leg1")["woken"], false);
    assert!(host.notices().is_empty());

    poll(host.as_ref(), "leg1").await.unwrap();
    assert_eq!(host.row("leg1")["woken"], true);
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["dedupe_key"], "leg1");
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("job leg1 lost: legacy host job."));
    assert!(text.contains("no host process was probed or signalled"));
    assert!(!text.contains("full output:"));
    assert!(host.shells().is_empty());
    assert!(host.kills().is_empty());
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn claimed_legacy_stopping_cancelled_row_respects_room_waiter() {
    for with_waiter in [true, false] {
        let (state, host) = rig();
        if !with_waiter {
            host.without_room_waits();
        }
        host.put_row(
            "leg2",
            legacy_row(
                "leg2",
                "running",
                json!({ "background": false }),
            ),
        );
        reconcile(host.as_ref()).await.unwrap();
        let cancel_res = tool(
            (&state, &host),
            "s1",
            "job",
            json!({ "action": "cancel", "id": "leg2" }),
        )
        .await;
        assert!(cancel_res.ok);
        assert_eq!(cancel_res.output, "job leg2: stop requested");

        poll(host.as_ref(), "leg2").await.unwrap();
        let row = host.row("leg2");
        assert_eq!(row["state"], "lost");
        assert_eq!(row["cause"], "cancelled");
        assert!(row["stop_note"].is_null());
        if with_waiter {
            assert_eq!(host.notices().len(), 1);
            assert!(
                host.notices()[0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("no host process was probed or signalled")
            );
        } else {
            assert!(host.notices().is_empty());
        }
        assert!(host.shells().is_empty());
        assert!(host.kills().is_empty());
        host.assert_zero_legacy_calls();
    }
}

#[tokio::test]
async fn claimed_legacy_row_with_closed_owner_is_deleted_without_wake_or_rm() {
    let (_, host) = rig();
    host.mark_closed("s1");
    host.put_row(
        "leg3",
        legacy_row("leg3", "running", json!({ "background": true })),
    );
    poll(host.as_ref(), "leg3").await.unwrap();
    assert_eq!(host.row_count(), 0);
    assert!(host.notices().is_empty());
    assert!(host.removed().is_empty());
    assert!(host.shells().is_empty());
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn terminal_legacy_rows_preserve_state_and_refuse_host_output_reads() {
    for (state, exit_code) in [("done", Some(0)), ("failed", Some(2)), ("cancelled", None)] {
        let (jobs_state, host) = rig();
        host.put_row(
            "leg4",
            legacy_row(
                "leg4",
                state,
                json!({
                    "exit_code": exit_code,
                    "ended_ms": 995_000,
                    "read_offset": 12,
                    "woken": true
                }),
            ),
        );
        let status = tool(
            (&jobs_state, &host),
            "s1",
            "job",
            json!({ "action": "status", "id": "leg4" }),
        )
        .await;
        assert!(status.ok);
        assert!(status.output.contains("[historical host output is unavailable]"));
        assert!(!status.output.contains("may still be running"));

        let out = tool(
            (&jobs_state, &host),
            "s1",
            "job",
            json!({ "action": "output", "id": "leg4" }),
        )
        .await;
        assert!(!out.ok);
        assert_eq!(out.summary, "error [legacy_local_unsupported]");
        assert_eq!(host.row("leg4")["read_offset"], 12);
        assert_eq!(host.row("leg4")["state"], state);
        assert_eq!(host.row("leg4")["exit_code"], json!(exit_code));

        let job = crate::store::get_job(host.as_ref(), "leg4")
            .await
            .unwrap()
            .unwrap();
        crate::store::delete_job(host.as_ref(), &job).await.unwrap();
        assert_eq!(host.row_count(), 0);
        assert!(host.removed().is_empty());
        assert!(host.shells().is_empty());
        host.assert_zero_legacy_calls();
    }
}

#[tokio::test]
async fn unclaimed_row_without_sandbox_service_is_never_treated_as_legacy_local() {
    let (state, host) = rig();
    host.put_row(
        "unclaimed1",
        json!({
            "id": "unclaimed1",
            "session_id": "s1",
            "command": "echo hi",
            "description": "unclaimed",
            "started_ms": 990_000,
            "state": "failed",
            "exit_code": null,
            "dir": null,
            "background": false,
            "woken": false,
            "timeout_ms": null,
            "cause": "launch",
            "ended_ms": 990_001,
            "read_offset": 0,
            "polls": 0
        }),
    );
    let out = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": "unclaimed1" }),
    )
    .await;
    assert!(out.ok);
    assert!(out.output.contains("no new output"));
    host.assert_zero_legacy_calls();
}

#[tokio::test]
async fn deserializes_persisted_row_with_legacy_require_sandbox_field() {
    let (_, host) = rig();
    host.put_row(
        "oldspec",
        json!({
            "id": "oldspec",
            "session_id": "s1",
            "command": "echo hi",
            "description": "",
            "started_ms": 990_000,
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
            }
        }),
    );
    let job = crate::store::get_job(host.as_ref(), "oldspec")
        .await
        .unwrap()
        .unwrap();
    assert!(!job.is_legacy_local());
    assert!(job.launch.is_some());
}
