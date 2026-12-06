use super::*;

const WAITING: &str = "I'll wait for the job.";
const ANSWER: &str = "The shell command finished.";
const CANCELLED_ANSWER: &str = "The shell command was cancelled.";
const UNRELATED_ANSWER: &str = "The unrelated answer goes in the feed.";

pub(super) fn model_answer(
    call: usize,
    req: &CompleteReq,
    cancelled: bool,
) -> Result<Payload, KernelError> {
    let content = match call {
        1 => {
            assert!(
                req.messages
                    .iter()
                    .any(|m| m.content.contains("moved to the background"))
            );
            WAITING
        }
        2 => {
            let result_text = if cancelled {
                "cancelled"
            } else {
                "shell result"
            };
            assert!(
                req.messages.iter().any(|m| {
                    m.content
                        .contains("Your final response goes to the owner in your DM.")
                        && m.content.contains(result_text)
                }),
                "the job notice must inherit the owner DM route"
            );
            if cancelled { CANCELLED_ANSWER } else { ANSWER }
        }
        3 if cancelled => UNRELATED_ANSWER,
        _ => panic!("unexpected model call {call}"),
    };
    Payload::json(&CompleteRes {
        content: content.to_owned(),
        tool_calls: Vec::new(),
        finish_reason: "stop".to_owned(),
        usage: None,
    })
}

async fn job_holds(kernel: &Kernel, sid: &str) -> Vec<Value> {
    let result: Value = call(
        kernel,
        "service.dyna_responsibilities",
        "list",
        json!({
            "session_id": sid, "kind": "job"
        }),
    )
    .await;
    result["holds"].as_array().unwrap().clone()
}

async fn start_waiting_job() -> (DynachoHost, Arc<StopFixture>, String, String) {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let fixture = Arc::new(StopFixture {
        background: true,
        ..StopFixture::default()
    });
    let sid = setup(&host, Arc::clone(&fixture)).await;
    let kernel = &host.kernel;
    let _: Value = call(kernel, ROOMS, "owner_dm", json!({
        "room_id": ROOM, "session_id": sid, "text": "Run a shell job and tell me how it finishes."
    })).await;
    timeout(LIMIT, fixture.settled.notified())
        .await
        .expect("the owner DM turn should settle waiting");
    let feed: Vec<Value> = call(kernel, ROOMS, "read_feed", json!({"room_id": ROOM})).await;
    let (_, id) = fixture
        .dir
        .get()
        .unwrap_or_else(|| panic!("the initial turn did not start a job: {feed:?}"))
        .rsplit_once('/')
        .unwrap();
    let running = job_row(kernel, id).await;
    assert_eq!(running["state"], "running");
    assert_eq!(running["background"], true);
    let holds = job_holds(kernel, &sid).await;
    assert_eq!(holds.len(), 1, "{holds:?}");
    assert_eq!(holds[0]["id"], id);
    assert!(feed.iter().any(|e| {
        e["post"]["text"]
            .as_str()
            .unwrap()
            .contains("waiting for 1 job")
    }));
    assert!(!feed.iter().any(|e| e["from"]["session"] == sid));
    let id = id.to_owned();
    (host, fixture, sid, id)
}

#[tokio::test]
async fn owner_dm_waits_on_a_real_background_job_and_gets_its_final_in_dm() {
    let (host, fixture, sid, id) = start_waiting_job().await;
    let kernel = &host.kernel;
    fixture.finished.store(true, Ordering::SeqCst);
    kernel
        .emit(TOPIC_POLL, Payload::json(&json!({ "job_id": id })).unwrap())
        .await
        .unwrap();
    timeout(LIMIT, fixture.settled.notified())
        .await
        .expect("the job result should wake and settle the next turn");
    let feed: Vec<Value> = call(kernel, ROOMS, "read_feed", json!({"room_id": ROOM})).await;
    assert_eq!(
        feed.iter().filter(|e| e["notice_kind"]["id"] == id).count(),
        1
    );
    let replies: Vec<_> = feed
        .iter()
        .filter(|e| e["from"]["session"] == sid)
        .collect();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["post"]["text"], ANSWER);
    assert_eq!(
        replies[0]["post"]["home"],
        json!({ "kind": "dm", "session": sid })
    );
    assert!(job_holds(kernel, &sid).await.is_empty());
    host.shutdown().await;
}

#[tokio::test]
async fn idle_cancellation_uses_the_owed_dm_route_once() {
    let (host, fixture, sid, id) = start_waiting_job().await;
    let kernel = &host.kernel;
    let cancel = json!(InvokeToolReq {
        session_id: sid.clone(),
        tool_name: "job".to_owned(),
        arguments: json!({ "action": "cancel", "id": id }),
        parent_call_id: None,
    });
    let accepted: InvokeToolRes = call(kernel, services::TOOLS, "invoke", cancel.clone()).await;
    assert!(accepted.ok, "{}", accepted.output);
    timeout(LIMIT, fixture.settled.notified())
        .await
        .expect("cancellation must wake the idle session");
    let rejected: InvokeToolRes = call(kernel, services::TOOLS, "invoke", cancel).await;
    assert!(!rejected.ok, "an already terminal job cannot cancel again");

    let _: Value = call(
        kernel,
        ROOMS,
        "owner_post",
        json!({ "room_id": ROOM, "mentions": ["@root"], "text": "Unrelated question." }),
    )
    .await;
    timeout(LIMIT, fixture.settled.notified())
        .await
        .expect("the unrelated feed turn must settle");

    let feed: Vec<Value> = call(kernel, ROOMS, "read_feed", json!({ "room_id": ROOM })).await;
    let notices: Vec<_> = feed
        .iter()
        .filter(|entry| entry["notice_kind"]["id"] == id)
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["notice_kind"]["status"], "cancelled");
    let replies: Vec<_> = feed
        .iter()
        .filter(|entry| entry["from"]["session"] == sid)
        .map(|entry| {
            (
                entry["post"]["text"].as_str().unwrap(),
                entry["post"]["home"].clone(),
            )
        })
        .collect();
    assert_eq!(
        replies,
        [
            (CANCELLED_ANSWER, json!({ "kind": "dm", "session": sid })),
            (UNRELATED_ANSWER, json!({ "kind": "feed" })),
        ]
    );
    assert!(job_holds(kernel, &sid).await.is_empty());
    host.shutdown().await;
}
