use std::sync::Arc;

use dyna_session_contracts::{DeliverReq, DeliverRes, METHOD_DELIVER, SESSION_INBOX};
use nacho_kernel::Payload;
use serde_json::{Value, json};

use super::{TestWorkflowsPlugin, mount_rooms_kernel};
use crate::support::{
    MockCodeModePlugin, MockLlmPlugin, SERVICE_ROOMS, call_json, create_room_ids,
};

#[tokio::test]
async fn engine_notice_without_an_owed_reply_explains_why_final_text_is_not_posted() {
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("The build needs a fix.", Vec::new());
    let (kernel, _) = mount_rooms_kernel(llm.clone(), Arc::new(MockCodeModePlugin::default()))
        .await
        .unwrap();
    let observer = Arc::new(TestWorkflowsPlugin::default());
    let _ = kernel
        .register_plugin(observer.clone(), Payload::empty())
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let delivered: DeliverRes = call_json(
        &kernel,
        SESSION_INBOX,
        METHOD_DELIVER,
        json!(DeliverReq {
            session_id: root_id,
            text: "CI failed".to_owned(),
            kind: "github".to_owned(),
            wake: true,
            ..DeliverReq::default()
        }),
    )
    .await
    .unwrap();
    assert!(delivered.woke);

    let settled = observer.wait_for_settled().await.unwrap();
    assert_eq!(settled["final_text"], "The build needs a fix.");
    assert!(llm.recorded()[0].messages.iter().any(|message| {
        message.content == concat!(
            "[Dyna] From the Dyna engine, as a system notice. No reply is delivered. ",
            "Your final text is not posted; use `post` to send a result someone is waiting for.\n\n",
            "CI failed"
        )
    }));
    let feed: Vec<Value> = call_json(
        &kernel,
        SERVICE_ROOMS,
        "read_feed",
        json!({"room_id": room_id}),
    )
    .await
    .unwrap();
    assert!(
        feed.iter()
            .any(|entry| entry["post"]["text"] == "CI failed")
    );
    assert!(
        !feed
            .iter()
            .any(|entry| entry["post"]["text"] == "The build needs a fix.")
    );
}
