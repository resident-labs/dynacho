use std::sync::Arc;

use serde_json::json;

use crate::api::on_event;
use crate::manifest::{SERVICE, TOPIC_LINK_READY, TOPIC_POLL};
use crate::state::JobsState;
use crate::tests::mock_host::{MockHost, rig, tool};

#[tokio::test]
async fn unknown_host_returns_error_listing_registered_hosts() {
    let (state, host) = rig();
    host.set_hosts(&["ovh-rise5", "hermeslab"]);
    let res = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "uptime", "description": "check load", "host": "missing" }),
    )
    .await;
    assert!(!res.ok);
    assert_eq!(res.summary, "error [unknown_host]");
    assert!(
        res.output.contains("hermeslab, ovh-rise5"),
        "{}",
        res.output
    );
    assert!(host.op_submits().is_empty());
}

#[tokio::test]
async fn host_command_without_grant_submits_delegated_op_and_warns_on_local() {
    let (state, host) = rig();
    host.set_hosts(&["ovh-rise5", "local"]);

    let pending = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "uname -a", "description": "check kernel", "host": "ovh-rise5" }),
    )
    .await;
    assert!(!pending.ok);
    assert_eq!(pending.summary, "approval pending");
    assert!(pending.output.contains("ovh-rise5"), "{}", pending.output);
    assert!(pending.output.contains("op_1"), "{}", pending.output);

    let submits = host.op_submits();
    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0]["kind"], "host.exec.ovh-rise5");
    assert_eq!(submits[0]["class"], "delegated");
    assert_eq!(submits[0]["room_id"], "room1");
    assert!(submits[0]["args"].get("room_id").is_none());
    assert_eq!(submits[0]["execute_service"], SERVICE);
    assert_eq!(
        submits[0]["card"]["title"],
        "asks to run commands on ovh-rise5"
    );
    assert_eq!(
        submits[0]["card"]["body"],
        "Run any command on ovh-rise5 until the session closes."
    );
    assert_eq!(submits[0]["card"]["details"]["grant_option"], true);

    let local_pending = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "ls", "description": "list local", "host": "local" }),
    )
    .await;
    assert!(!local_pending.ok);
    assert_eq!(local_pending.summary, "approval pending");
    let local_body = host.op_submits()[1]["card"]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        local_body.contains("Warning: this host runs dynacho-host"),
        "{local_body}"
    );
}

#[tokio::test]
async fn approved_host_command_probes_systemd_once_and_runs_remote() {
    let state = Arc::new(JobsState::new());
    let host = MockHost::new();
    host.set_hosts(&["ovh-rise5"]);
    host.approve_with(Arc::clone(&state));
    host.finish_on_start(0, "ok-remote\n");

    let first = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo ok-remote", "description": "echo on ovh", "host": "ovh-rise5" }),
    )
    .await;
    assert!(first.ok);
    assert_eq!(first.exit_code, Some(0));
    assert_eq!(first.output, "ok-remote\n");

    let second = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo again", "description": "echo again", "host": "ovh-rise5" }),
    )
    .await;
    assert!(second.ok);

    let execs = host.remote_execs();
    let probes = execs
        .iter()
        .filter(|(h, cmd)| h == "ovh-rise5" && cmd == "systemd-run --user --scope true")
        .count();
    assert_eq!(probes, 1);
    assert!(execs.iter().any(|(h, cmd)| {
        h == "ovh-rise5" && cmd.contains("systemd-run --user --scope -p RuntimeMaxSec=600")
    }));
}

#[tokio::test]
async fn host_command_falls_back_to_timeout_when_systemd_user_fails() {
    let state = Arc::new(JobsState::new());
    let host = MockHost::new();
    host.set_hosts(&["ovh-rise5"]);
    host.set_systemd_ok(false);
    host.approve_with(Arc::clone(&state));
    host.finish_on_start(0, "fallback-ok\n");

    let res = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "echo hi", "description": "fallback run", "host": "ovh-rise5" }),
    )
    .await;
    assert!(res.ok);
    assert_eq!(res.output, "fallback-ok\n");

    let execs = host.remote_execs();
    let start_cmd = execs
        .iter()
        .find(|(_, cmd)| cmd.contains("setsid -w"))
        .map(|(_, cmd)| cmd.as_str())
        .unwrap();
    assert!(
        start_cmd.contains("exec timeout 600 bash \"$d/cmd.sh\""),
        "{start_cmd}"
    );
    assert!(!start_cmd.contains("systemd-run"), "{start_cmd}");
}

#[tokio::test]
async fn background_host_job_polls_wakes_and_shows_host_in_status() {
    let state = Arc::new(JobsState::new());
    let host = MockHost::new();
    host.set_hosts(&["ovh-rise5"]);
    host.approve_with(Arc::clone(&state));

    let moved = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "sleep 600", "description": "long remote", "host": "ovh-rise5" }),
    )
    .await;
    assert!(moved.ok);
    let id = host.started()[0].clone();
    assert_eq!(host.row(&id)["host"], "ovh-rise5");
    assert_eq!(host.row(&id)["background"], true);
    assert_eq!(host.timers()[0]["input"]["delay_ms"], 5_000);

    let status = tool((&state, &host), "s1", "job", json!({ "action": "status" })).await;
    assert!(status.ok);
    assert!(
        status.output.contains(" on ovh-rise5:"),
        "{}",
        status.output
    );

    host.finish_job(&id, 0, "remote done\n");
    on_event(host.as_ref(), TOPIC_POLL, json!({ "job_id": id })).await;

    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0]["text"].as_str().unwrap().contains("remote done"),
        "{}",
        notices[0]
    );
    assert!(host.shells().is_empty());
}

#[tokio::test]
async fn guest_forwards_host_run_and_non_local_job_manage_over_link() {
    let (state, host) = rig();
    host.set_guest(true);
    host.set_link_reply(json!({
        "ok": true,
        "summary": "job status",
        "output": "job j_remote running for 5s on ovh-rise5: make",
        "additions": 0,
        "deletions": 0
    }));

    let run = tool(
        (&state, &host),
        "s1",
        "run_command",
        json!({ "command": "make", "description": "build remote", "host": "ovh-rise5" }),
    )
    .await;
    assert!(run.ok);

    let out = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "output", "id": "j_remote" }),
    )
    .await;
    assert!(out.ok);

    let cancel = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": "j_remote" }),
    )
    .await;
    assert!(cancel.ok);

    let status_all = tool((&state, &host), "s1", "job", json!({ "action": "status" })).await;
    assert!(status_all.ok);
    assert!(
        status_all.output.contains("j_remote"),
        "{}",
        status_all.output
    );

    let calls = host.link_calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0]["service"], SERVICE);
    assert_eq!(calls[0]["method"], "link_host_job");
    assert_eq!(calls[1]["method"], "link_host_manage");
    assert_eq!(calls[1]["payload"]["action"], "output");
    assert_eq!(calls[2]["method"], "link_host_manage");
    assert_eq!(calls[2]["payload"]["action"], "cancel");
    assert_eq!(calls[3]["method"], "link_host_manage");
    assert_eq!(calls[3]["payload"]["action"], "status");

    on_event(host.as_ref(), TOPIC_LINK_READY, json!({})).await;
    assert_eq!(host.link_allows().len(), 1);
    assert_eq!(
        host.link_allows()[0]["methods"],
        json!(["link_host_job", "link_host_manage"])
    );
}
