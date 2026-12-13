use super::*;
use nacho_contracts::agent::SteerRes;
use nacho_contracts::llm::CompleteReq;
use nacho_contracts::session::GetEventsRes;

const HOLD: &str = "build-review";
const ORIGINAL: &str = "The build passed.";
const STEER: &str = "Please report the test result instead.";
const UPDATED: &str = "The tests passed.";

#[tokio::test]
async fn released_hold_updates_context_without_losing_the_owed_reply() -> Result<(), KernelError> {
    owner_turn(true, None).await
}

#[tokio::test]
async fn unchanged_hold_does_not_reopen_the_answer() -> Result<(), KernelError> {
    owner_turn(false, None).await
}

#[tokio::test]
async fn queued_visible_and_hidden_steers_reopen_the_answer() -> Result<(), KernelError> {
    owner_turn(false, Some(true)).await?;
    owner_turn(false, Some(false)).await
}

#[tokio::test]
async fn passive_refresh_does_not_mask_a_hidden_steer() -> Result<(), KernelError> {
    owner_turn(true, Some(false)).await
}

async fn owner_turn(release_hold: bool, steer_visibility: Option<bool>) -> Result<(), KernelError> {
    let gate = Arc::new(CompletionGate::default());
    let llm = Arc::new(MockLlmPlugin {
        next_gate: Mutex::new(Some(gate.clone())),
        ..Default::default()
    });
    llm.push(ORIGINAL, Vec::new());
    llm.push(
        if steer_visibility.is_some() {
            UPDATED
        } else {
            ""
        },
        Vec::new(),
    );
    let (kernel, _) = mount_rooms_with_resp_kernel(llm.clone(), Arc::default()).await?;
    let observer = Arc::new(TestWorkflowsPlugin::default());
    kernel
        .register_plugin(observer.clone(), Payload::empty())
        .await?;
    let (room, sid) = create_room_ids(&kernel).await?;
    open_request(&kernel, &room, &sid).await?;
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .map_err(|_| KernelError::plugin("timeout", "first completion did not start"))?;
    assert!(
        llm.recorded()[0]
            .messages
            .iter()
            .any(|m| m.content.contains("Holds: build-review"))
    );
    change_input(&kernel, &sid, release_hold, steer_visibility).await?;
    gate.release.notify_one();

    let settled = observer
        .wait_for_settled()
        .await
        .ok_or_else(|| KernelError::plugin("timeout", "owner turn did not settle"))?;
    let answer = assert_completions(&llm.recorded(), release_hold, steer_visibility.is_some());
    assert_eq!(settled["outcome"], "completed");
    assert_eq!(settled["final_text"], answer);
    assert_owner_reply(&kernel, &room, &sid, answer).await?;
    assert_session_context(&kernel, &sid, release_hold, steer_visibility).await
}

fn assert_completions(requests: &[CompleteReq], release_hold: bool, steered: bool) -> &'static str {
    assert_eq!(requests.len(), 1 + usize::from(steered));
    if steered {
        assert!(requests[1].messages.iter().any(|m| m.content == STEER));
        if release_hold {
            assert!(
                requests[1]
                    .messages
                    .iter()
                    .any(|m| m.content.starts_with("Contacts: you=root")
                        && !m.content.contains("Holds:"))
            );
        }
        UPDATED
    } else {
        ORIGINAL
    }
}

fn hold(sid: &str) -> Value {
    json!({"plugin_id": "dyna.test_satellite", "session_id": sid, "kind": "goal", "id": HOLD})
}

async fn open_request(kernel: &Kernel, room: &str, sid: &str) -> Result<(), KernelError> {
    call_json::<Value>(kernel, "service.test_satellite", "hold", hold(sid)).await?;
    call_json::<Value>(
        kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({
            "room_id": room, "text": "Report the build result.", "mentions": ["@root"],
        }),
    )
    .await?;

    Ok(())
}

async fn change_input(
    kernel: &Kernel,
    sid: &str,
    release_hold: bool,
    steer_visibility: Option<bool>,
) -> Result<(), KernelError> {
    if release_hold {
        let res: Value = call_json(kernel, "service.test_satellite", "release", hold(sid)).await?;
        assert_eq!(res["released"], true);
    }
    if let Some(visible) = steer_visibility {
        let res: SteerRes = call_json(
            kernel,
            services::LOOP,
            "steer",
            json!({
                "session_id": sid, "content": STEER, "visible": visible,
            }),
        )
        .await?;
        assert_eq!(res.queued, 1);
    }
    Ok(())
}

async fn assert_owner_reply(
    kernel: &Kernel,
    room: &str,
    sid: &str,
    answer: &str,
) -> Result<(), KernelError> {
    let feed: Vec<Value> =
        call_json(kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": room})).await?;
    let replies: Vec<_> = feed
        .iter()
        .filter(|entry| entry["from"]["session"] == sid)
        .collect();
    assert_eq!(replies.len(), 1, "feed: {feed:?}");
    assert_eq!(replies[0]["post"]["text"], answer);
    assert_eq!(replies[0]["post"]["mentions"], json!([{"kind": "owner"}]));
    Ok(())
}

async fn assert_session_context(
    kernel: &Kernel,
    sid: &str,
    released: bool,
    steer_visibility: Option<bool>,
) -> Result<(), KernelError> {
    let log: GetEventsRes = call_json(
        kernel,
        services::SESSION,
        "get_events",
        json!({"session_id": sid}),
    )
    .await?;
    let snapshots: Vec<_> = log
        .events
        .iter()
        .filter(|event| event.kind == "context_message")
        .filter_map(|event| event.payload["content"].as_str())
        .filter(|content| content.starts_with("Contacts: you=root"))
        .collect();
    assert_eq!(snapshots.len(), 1 + usize::from(released));
    assert!(snapshots[0].contains("Holds: build-review"));
    if released {
        assert!(!snapshots[1].contains("Holds:"));
    }
    if let Some(visible) = steer_visibility {
        let kind = if visible {
            "user_message"
        } else {
            "context_message"
        };
        assert!(
            log.events
                .iter()
                .any(|event| event.kind == kind && event.payload["content"] == STEER)
        );
    }
    Ok(())
}
