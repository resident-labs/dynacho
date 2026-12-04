use std::sync::Arc;

use serde_json::json;

use crate::tests::mock_host::{MockHost, rig, tool};

async fn background_script() -> (crate::state::JobsState, Arc<MockHost>, String) {
    let (state, host) = rig();
    host.set_sandbox("box-a");
    host.set_boxed_tools_digest(&"0".repeat(64));
    let output = tool(
        (&state, &host),
        "s1",
        "code_exec",
        json!({ "code": "return await tools.history({action: 'list'})" }),
    )
    .await;
    let id = host.started()[0].clone();
    assert!(output.ok);
    assert_eq!(host.row(&id)["background"], true);
    assert_eq!(host.boxed_tools_calls()[0].0, "issue_boxed_run");
    (state, host, id)
}

#[tokio::test]
async fn cancelling_a_boxed_script_revokes_its_grant_before_the_stop_probe() {
    let (state, host, id) = background_script().await;
    let result = tool(
        (&state, &host),
        "s1",
        "job",
        json!({ "action": "cancel", "id": id }),
    )
    .await;
    assert!(result.ok);
    assert_eq!(host.row(&id)["state"], "stopping");
    assert!(host.kills().is_empty());
    assert_eq!(
        host.boxed_tools_calls()[1],
        (
            "revoke_boxed_run".to_owned(),
            json!({ "session_id": "s1", "run_id": id })
        )
    );
}

#[tokio::test]
async fn losing_a_boxed_script_revokes_its_grant() {
    let (_, host, id) = background_script().await;
    host.lose(&id);
    crate::poll::poll(host.as_ref(), &id).await.unwrap();
    assert_eq!(host.row(&id)["state"], "lost");
    assert_eq!(
        host.boxed_tools_calls()[1],
        (
            "revoke_boxed_run".to_owned(),
            json!({ "session_id": "s1", "run_id": id })
        )
    );
}

#[tokio::test]
async fn closing_the_session_revokes_its_running_script_grant() {
    let (_, host, id) = background_script().await;
    crate::api::on_event(
        host.as_ref(),
        crate::manifest::TOPIC_SESSION_CLOSED,
        json!({ "closed": ["s2"] }),
    )
    .await;
    assert_eq!(host.boxed_tools_calls().len(), 1);
    host.mark_closed("s1");
    crate::api::on_event(
        host.as_ref(),
        crate::manifest::TOPIC_SESSION_CLOSED,
        json!({ "closed": ["s1"] }),
    )
    .await;
    assert_eq!(host.row(&id)["state"], "stopping");
    assert_eq!(
        host.boxed_tools_calls()[1],
        (
            "revoke_boxed_run".to_owned(),
            json!({ "session_id": "s1", "run_id": id })
        )
    );
}
