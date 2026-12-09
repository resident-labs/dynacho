use serde_json::{Value, json};

use crate::poll::poll;
use crate::tests::mock_host::{rig, tool};
use crate::tools::mounted;

pub(super) fn event(session_id: &str, text: String) -> Value {
    json!({ "session_id": session_id, "kind": "activity", "payload": { "text": text } })
}

#[cfg(feature = "native")]
fn recovered_foreground_job() -> crate::store::Job {
    use crate::store::{Job, JobKind, JobState};

    Job {
        id: "j-recovered".to_owned(),
        session_id: "owner-session".to_owned(),
        command: "private command".to_owned(),
        description: "private description".to_owned(),
        started_ms: 1_000_000,
        state: JobState::Running,
        exit_code: None,
        dir: Some("/private/path".to_owned()),
        wake_on_completion: false,
        woken: false,
        timeout_ms: None,
        cause: None,
        stop_note: None,
        ended_ms: None,
        read_offset: 0,
        polls: 0,
        sandbox_service: None,
        sandbox_generation: None,
        launch: None,
        error: None,
        launch_ms: None,
        kind: JobKind::Workspace,
        stream_tail: None,
    }
}

#[cfg(feature = "native")]
#[tokio::test(start_paused = true)]
async fn recovered_foreground_job_appends_before_a_racing_completion_and_never_replays() {
    use std::time::Duration;

    use crate::store::{End, JobState, finish, insert_job};

    let (_, host) = rig();
    let job = recovered_foreground_job();
    let id = &job.id;
    let host = host.as_ref();
    insert_job(host, &job).await.unwrap();
    let pause = host.pause_next("append_event");
    let race = async {
        tokio::time::timeout(Duration::from_secs(1), pause.entered.notified())
            .await
            .unwrap();
        assert_eq!(host.row(id)["background"], true);
        let mut ending = std::pin::pin!(finish(
            host,
            id,
            End {
                state: JobState::Done,
                code: Some(0),
                cause: None,
                stop_note: None,
                ended_ms: Some(1_042_000),
                error: None,
            }
        ));
        tokio::select! {
            biased;
            _ = &mut ending => panic!("completion overtook the background append"),
            () = std::future::ready(()) => {},
        }
        assert_eq!(host.row(id)["state"], "running");
        pause.resume.notify_one();
        assert!(ending.await.unwrap().is_some());
    };
    tokio::join!(mounted(host), race);
    assert!(host.notices().is_empty());

    mounted(host).await;
    poll(host, id).await.unwrap();
    poll(host, id).await.unwrap();
    assert_eq!(host.notices().len(), 1);
    assert_eq!(
        host.activity_calls(),
        [event(
            "owner-session",
            format!("Job {id} moved to the background")
        )]
    );
}

#[tokio::test]
async fn append_errors_neither_retry_activity_nor_change_background_delivery() {
    let (state, host) = rig();
    host.fail_activity(1);
    let res = tool(
        (&state, &host),
        "s2",
        "run_command",
        json!({"command": "private command", "description": "private description"}),
    )
    .await;
    let id = &host.started()[0];
    assert!(res.ok);
    assert_eq!(host.row(id)["background"], true);
    assert_eq!(host.job_holder(id).as_deref(), Some("s2"));
    assert!(host.notices().is_empty());
    host.finish_job(id, 17, "private output");
    poll(host.as_ref(), id).await.unwrap();
    assert_eq!(host.row(id)["state"], "failed");
    assert_eq!(host.row(id)["woken"], true);
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["wake"], true);
    assert_eq!(notices[0]["session_id"], "s2");
    assert_eq!(notices[0]["dedupe_key"], *id);

    mounted(host.as_ref()).await;
    poll(host.as_ref(), id).await.unwrap();
    assert_eq!(host.notices(), notices);
    assert_eq!(
        host.activity_calls(),
        [event("s2", format!("Job {id} moved to the background"))]
    );
}

fn background_feed(id: &str) -> Value {
    json!({
        "session_id": "",
        "scope_id": "room-of-s2",
        "text": format!("Job {id} moved to the background"),
        "kind": "job",
        "wake": false,
        "immediate": false,
        "dedupe_key": format!("job-background:{id}"),
    })
}

#[tokio::test]
async fn background_transition_posts_one_quiet_scope_notice_without_private_data() {
    let (state, host) = rig();
    let res = tool(
        (&state, &host),
        "s2",
        "run_command",
        json!({"command": "private command", "description": "private description"}),
    )
    .await;
    let id = host.started()[0].clone();
    assert!(res.ok);
    assert_eq!(host.feed_notices(), [background_feed(&id)]);
    assert!(host.notices().is_empty());
    assert!(!host.feed_notices()[0].to_string().contains("private"));

    let again = crate::store::begin_background(host.as_ref(), &id).await.unwrap();
    assert!(again.is_some());
    assert_eq!(host.feed_notices().len(), 1);
    assert_eq!(host.activity_calls().len(), 1);
}

#[tokio::test]
async fn feed_notice_errors_neither_fail_the_job_nor_retry() {
    let (state, host) = rig();
    host.fail_feed(1);
    let res = tool(
        (&state, &host),
        "s2",
        "run_command",
        json!({"command": "make", "description": "build"}),
    )
    .await;
    let id = host.started()[0].clone();
    assert!(res.ok);
    assert_eq!(host.row(&id)["background"], true);
    assert!(host.feed_notices().is_empty());
    crate::store::begin_background(host.as_ref(), &id).await.unwrap();
    assert!(host.feed_notices().is_empty());
}
