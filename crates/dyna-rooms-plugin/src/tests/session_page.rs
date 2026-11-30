use super::*;

use nacho_contracts::ui::{UiActionRes, UiSurface};

async fn act(state: &RoomsState, host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.session-composer",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": action_id,
        "payload": payload,
    });
    decode(owner_call(state, host, "ui_action", req).await.unwrap()).unwrap()
}

async fn page(state: &RoomsState, host: &FakeHost) -> String {
    let value = owner_call(
        state,
        host,
        "render_ui",
        json!({ "slot": "dyna_rooms_session" }),
    )
    .await
    .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    assert_eq!(surface.id, "dyna.rooms.session-view");
    serde_json::to_string(&surface).unwrap()
}

fn select(host: &FakeHost, room_id: &str, session_id: Option<&str>) {
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.to_owned());
    *host.ui_session.lock().unwrap_or_else(|e| e.into_inner()) = session_id.map(str::to_owned);
}

#[tokio::test]
async fn the_page_has_a_header_with_a_way_back_and_a_composer_for_the_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    select(&host, room_id, Some(&lead.session.id));
    let rendered = page(&state, &host).await;
    assert!(rendered.contains(&created.room.name));
    assert!(rendered.contains("\"lead\""));
    assert!(rendered.contains("\"idle\""));
    assert!(rendered.contains("ui.select_room"));
    assert!(rendered.contains("rooms.post_dm"));
    assert!(rendered.contains("Message lead"));
    assert!(rendered.contains(&format!("dyna.rooms.session-composer.{}", lead.session.id)));
    assert!(rendered.contains(&format!("dyna.rooms.session-scroll.{}", lead.session.id)));
}

#[tokio::test]
async fn only_this_sessions_dms_are_shown_in_both_directions() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let other = start_child(&state, &host, room_id, "other", &created.root_session.id).await;
    select(&host, room_id, Some(&lead.session.id));
    assert!(
        act(&state, &host, "rooms.post_dm", json!({ "text": "hi lead" }))
            .await
            .ok
    );
    select(&host, room_id, Some(&other.session.id));
    assert!(
        act(
            &state,
            &host,
            "rooms.post_dm",
            json!({ "text": "hi other" })
        )
        .await
        .ok
    );
    let _ = link_call(
        &state,
        &host,
        "post_notice",
        json!({"room_id": room_id, "text": "feed note"}),
    )
    .await
    .unwrap();
    let _ = tool_call(
        &state,
        &host,
        &lead.session.id,
        "post",
        json!({ "text": "lead answers" }),
    )
    .await;
    let _ = tool_call(
        &state,
        &host,
        &other.session.id,
        "post",
        json!({ "text": "other answers" }),
    )
    .await;

    select(&host, room_id, Some(&lead.session.id));
    let rendered = page(&state, &host).await;
    assert!(rendered.contains("hi lead"));
    assert!(rendered.contains("lead answers"));
    assert!(!rendered.contains("hi other"));
    assert!(!rendered.contains("other answers"));
    assert!(!rendered.contains("feed note"));
}

#[tokio::test]
async fn post_dm_posts_a_dm_to_the_selected_session_as_the_owner() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    select(&host, room_id, Some(&lead.session.id));
    let res = act(
        &state,
        &host,
        "rooms.post_dm",
        json!({ "text": "hello", "value": "hello" }),
    )
    .await;
    assert!(res.ok, "{:?}", res.message);
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let dm = feed.iter().find(|e| e.post.text == "hello").unwrap();
    assert_eq!(dm.from, Principal::Owner);
    assert_eq!(dm.surface, Surface::Dm);
    assert_eq!(
        dm.post.mentions,
        vec![Principal::session(lead.session.id.clone())]
    );
    assert_eq!(dm.deliveries.len(), 1);
}

#[tokio::test]
async fn blank_text_posts_nothing_and_no_selected_session_fails() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    select(&host, room_id, Some(&lead.session.id));
    let before = store::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .len();
    assert!(
        act(&state, &host, "rooms.post_dm", json!({ "text": "  " }))
            .await
            .ok
    );
    assert_eq!(
        store::read_feed(&host, room_id, 0, None)
            .await
            .unwrap()
            .len(),
        before
    );

    select(&host, room_id, None);
    let res = act(&state, &host, "rooms.post_dm", json!({ "text": "hello" })).await;
    assert!(!res.ok);
    assert!(res.message.is_some());
    assert_eq!(
        store::read_feed(&host, room_id, 0, None)
            .await
            .unwrap()
            .len(),
        before
    );
}

#[tokio::test]
async fn without_a_selected_session_the_page_is_one_muted_line() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    select(&host, &created.room.id, Some("ses_gone"));
    let rendered = page(&state, &host).await;
    assert!(rendered.contains("No session selected"));
    assert!(!rendered.contains("rooms.post_dm"));
}

#[tokio::test]
async fn registering_adds_the_session_view_and_its_provider() {
    let host = FakeHost::default();
    crate::ui::register_providers(&host).await;
    let calls = host.shell_calls.lock().unwrap().clone();
    assert!(calls.iter().any(|(m, i)| m == "register_view"
        && i["id"] == "dyna.session"
        && i["slot"] == "dyna_rooms_session"));
    assert!(
        calls
            .iter()
            .any(|(m, i)| m == "register_slot_provider" && i["slot"] == "dyna_rooms_session")
    );
}

#[tokio::test]
async fn a_reply_written_when_the_turn_ends_with_text_shows_on_the_page() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    select(&host, room_id, Some(&lead.session.id));
    assert!(
        act(&state, &host, "rooms.post_dm", json!({ "text": "status?" }))
            .await
            .ok
    );
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: lead.session.id.clone(),
            turn_id: 1,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "all green".to_owned(),
            },
            steps_executed: 1,
        }));
    wake::wake_session(&state, &host, room_id, &lead.session.id)
        .await
        .unwrap();
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let reply = feed.iter().find(|e| e.post.text == "all green").unwrap();
    assert_eq!(reply.surface, Surface::Session);
    let rendered = page(&state, &host).await;
    assert!(rendered.contains("status?"));
    assert!(rendered.contains("all green"));
}
