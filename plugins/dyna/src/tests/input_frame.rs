use dyna_room::api::StartSessionReq;
use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;

fn queue_ok(host: &FakeHost, session_id: &str, turn_id: u64, answer: &str) {
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: session_id.to_owned(),
            turn_id,
            step: 1,
            phase: LoopPhase::Completed {
                answer: answer.to_owned(),
            },
            steps_executed: 1,
        }));
}

async fn setup_buddy() -> (RoomsState, FakeHost, String, String, String) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let root_id = created.root_session.id.clone();
    let start_req = StartSessionReq {
        branch: None,
        repo: None,
        room_id: room_id.clone(),
        name: "chat-buddy".to_owned(),
        parent: Some(root_id.clone()),
        host: String::new(),
        runtime: None,
        profile: "test".to_owned(),
        goal: String::new(),
        done_when: String::new(),
        brief: "say hi".to_owned(),
        behavior: Default::default(),
        handler_service: None,
        handler_owner: None,
        step_budget: None,
    };
    let child = ops::start_session(&state, &host, Principal::session(&root_id), start_req)
        .await
        .unwrap();
    (state, host, room_id, root_id, child.session.id)
}

#[tokio::test]
async fn wake_prompt_frames_parent_brief_and_child_result() {
    let (state, host, room_id, root_id, child_id) = setup_buddy().await;

    queue_ok(&host, &child_id, 1, "hi back");
    wake::wake_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    assert_eq!(
        host.turn_reqs.lock().unwrap()[0].prompt,
        "[Dyna] From your parent \"root\", as a session brief or result. Your final response goes to your parent \"root\" in the feed.\n\nsay hi"
    );

    queue_ok(&host, &root_id, 2, "got it");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        host.turn_reqs.lock().unwrap()[1].prompt,
        "[Dyna] From your child \"chat-buddy\", as a session brief or result. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\nhi back"
    );
}

#[tokio::test]
async fn wake_prompt_frames_child_feed_post_and_owner_dm() {
    let (state, host, room_id, root_id, child_id) = setup_buddy().await;
    queue_ok(&host, &child_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    queue_ok(&host, &root_id, 2, "ok");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    host.turn_reqs.lock().unwrap().clear();

    let feed_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(&child_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "feed note".to_owned(),
            mentions: vec!["@root".to_owned()],
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(&state, &host, feed_in).await.unwrap();
    host.set_now_ms(1_700_000_060_000);
    queue_ok(&host, &root_id, 3, "noted");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        host.turn_reqs.lock().unwrap()[0].prompt,
        "[Dyna] From your child \"chat-buddy\", in the room feed. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\nfeed note"
    );

    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": &room_id, "session_id": &child_id, "text": "private note"}),
    )
    .await
    .unwrap();
    queue_ok(&host, &child_id, 4, "seen");
    wake::wake_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    assert_eq!(
        host.turn_reqs.lock().unwrap()[1].prompt,
        "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.\n\nprivate note"
    );
}

#[tokio::test]
async fn child_result_inherits_owed_owner_dm_reply_target_in_frame() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": room_id, "session_id": root_id, "text": "review PR"}),
    )
    .await
    .unwrap();
    let child_req = StartSessionReq {
        branch: None,
        repo: None,
        room_id: room_id.clone(),
        name: "reviewer".to_owned(),
        parent: Some(root_id.clone()),
        host: String::new(),
        runtime: None,
        profile: "test".to_owned(),
        goal: String::new(),
        done_when: String::new(),
        brief: "check diff".to_owned(),
        behavior: Default::default(),
        handler_service: None,
        handler_owner: None,
        step_budget: None,
    };
    let child = ops::start_session(&state, &host, Principal::session(root_id), child_req)
        .await
        .unwrap();
    queue_ok(&host, root_id, 1, "waiting for reviewer");
    wake::wake_session(&state, &host, room_id, root_id).await.unwrap();

    queue_ok(&host, &child.session.id, 1, "all good");
    wake::wake_session(&state, &host, room_id, &child.session.id)
        .await
        .unwrap();

    host.turn_reqs.lock().unwrap().clear();
    host.set_now_ms(1_700_000_060_000);
    queue_ok(&host, root_id, 2, "PR looks good");
    wake::wake_session(&state, &host, room_id, root_id).await.unwrap();

    assert_eq!(
        host.turn_reqs.lock().unwrap()[0].prompt,
        "[Dyna] From your child \"reviewer\", as a session brief or result. Your final response goes to the owner in your DM.\n\nall good"
    );
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let reply = feed.iter().find(|e| e.post.text == "PR looks good").unwrap();
    assert_eq!(
        reply.post.home,
        dyna_room::types::Conversation::Dm {
            session: root_id.clone(),
        }
    );
}
