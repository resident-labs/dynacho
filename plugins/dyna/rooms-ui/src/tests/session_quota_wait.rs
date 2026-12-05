use super::*;

async fn page(host: &FakeHost) -> String {
    let value = owner_call(host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: nacho_contracts::ui::UiSurface = decode(value).unwrap();
    serde_json::to_string(&surface).unwrap()
}

#[tokio::test]
async fn a_deferred_session_shows_one_waiting_for_quota_row() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let retry_at = host.now_ms() + 3_600_000;
    host.rooms_kv_put(
        "dyna_rooms_sess",
        &format!("sess:{}", lead.session.id),
        json!({
            "availability_wait": {
                "provider_id": "mock",
                "model": "default",
                "retry_at_ms": retry_at,
                "signal": 0
            }
        }),
    )
    .await;

    let rendered = page(&host).await;

    assert_eq!(
        rendered.matches("Waiting for quota").count(),
        1,
        "one live status row covers the wait: {rendered}"
    );
    assert!(rendered.contains("until 11:13 PM"), "{rendered}");
    assert!(
        rendered.contains("Settings &gt; Accounts") || rendered.contains("Settings > Accounts")
    );
    assert!(
        rendered.contains("No messages yet"),
        "it still shows the empty log"
    );
    assert!(!rendered.contains("turn failed"));
}

#[tokio::test]
async fn a_session_without_a_wait_shows_no_quota_row() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));

    let rendered = page(&host).await;

    assert!(!rendered.contains("Waiting for quota"), "{rendered}");
}
