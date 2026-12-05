use super::*;
use nacho_contracts::session::GetEventsRes;

const INITIAL: &str = "initial owner input";
const STEER: &str = "one owner DM during a tool call";
const ANSWER: &str = "done without another model step";

#[tokio::test]
async fn a_boxed_sessions_midturn_dm_is_applied_once_and_the_turn_ends() -> Result<(), KernelError>
{
    let llm = Arc::new(MockLlmPlugin::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let codemode = Arc::new(MockCodeModePlugin {
        entered: Some(Arc::clone(&entered)),
        release: Some(Arc::clone(&release)),
        ..MockCodeModePlugin::default()
    });
    let kernel = mount_base_kernel(Arc::clone(&llm), codemode).await.unwrap();
    kernel
        .register_plugin(
            Arc::new(DynaRoomsNativePlugin::new()),
            Payload::json(&json!({"remote_runtime":"incus"})).unwrap(),
        )
        .await
        .unwrap();
    let listener = Arc::new(TestWorkflowsPlugin::default());
    kernel
        .register_plugin(listener.clone(), Payload::empty())
        .await
        .unwrap();
    let (room_id, sid) = create_room_ids(&kernel).await.unwrap();
    for id in ["first", "second"] {
        llm.push(
            "run a tool",
            vec![ToolCall {
                id: id.to_owned(),
                name: "code_exec".to_owned(),
                arguments: r#"{"code":"return 1"}"#.to_owned(),
            }],
        );
    }
    llm.push(ANSWER, Vec::new());

    dm(&kernel, (&room_id, &sid), INITIAL).await?;
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    dm(&kernel, (&room_id, &sid), STEER).await?;
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    release.notify_one();

    let settled = listener.wait_for_settled().await.unwrap();
    assert_eq!(settled["outcome"], "completed");
    assert_eq!(settled["final_text"], ANSWER);
    assert_eq!(
        llm.recorded().len(),
        3,
        "the hook continued after the final answer"
    );
    assert_user_events(&kernel, (&room_id, &sid)).await
}

async fn dm(kernel: &Kernel, ids: (&str, &str), text: &str) -> Result<(), KernelError> {
    call_json::<Value>(
        kernel,
        SERVICE_ROOMS,
        "owner_dm",
        json!({
            "room_id": ids.0, "session_id": ids.1, "text": text,
        }),
    )
    .await
    .map(|_| ())
}

async fn assert_user_events(kernel: &Kernel, ids: (&str, &str)) -> Result<(), KernelError> {
    let log: GetEventsRes = call_json(
        kernel,
        services::SESSION,
        "get_events",
        json!({"session_id":ids.1}),
    )
    .await?;
    let user_events: Vec<&str> = log
        .events
        .iter()
        .filter(|event| event.kind == "user_message")
        .filter_map(|event| event.payload["content"].as_str())
        .collect();
    assert_eq!(user_events.len(), 2, "unexpected extra input or turn");
    assert!(user_events[0].ends_with(INITIAL));
    assert!(user_events[1].ends_with(STEER));

    let pending: Vec<Value> = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_pending",
        json!({
            "room_id": ids.0, "session_id": ids.1,
        }),
    )
    .await?;
    assert!(
        pending.is_empty(),
        "an input would wake the settled session again"
    );
    Ok(())
}
