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
                "retry_at_ms": retry_at
            }
        }),
    )
    .await;

    let rendered = page(&host).await;

    assert_eq!(
        rendered.matches("Waiting for mock quota").count(),
        1,
        "one live status row names the provider: {rendered}"
    );
    assert!(rendered.contains("until 11:13 PM"), "{rendered}");
    assert!(
        rendered.contains("Clear the limit in Settings &gt; Accounts to retry sooner.")
            || rendered.contains("Clear the limit in Settings > Accounts to retry sooner."),
        "the row says how to recheck sooner: {rendered}"
    );
    assert!(
        rendered.contains("No messages yet"),
        "it still shows the empty log"
    );
    assert!(!rendered.contains("turn failed"));
}

#[tokio::test]
async fn a_multi_day_wait_shows_the_date_and_the_way_out() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let retry_at = host.now_ms() + 2 * 86_400_000;
    host.rooms_kv_put(
        "dyna_rooms_sess",
        &format!("sess:{}", lead.session.id),
        json!({
            "availability_wait": {
                "provider_id": "claude",
                "model": "sonnet",
                "retry_at_ms": retry_at
            }
        }),
    )
    .await;

    let rendered = page(&host).await;

    assert!(rendered.contains("Waiting for claude quota"), "{rendered}");
    assert!(
        rendered.contains("until Nov 16, 10:13 PM"),
        "a wait past today carries the date: {rendered}"
    );
    assert!(
        rendered.contains("to retry sooner"),
        "the row tells the owner how to clear it: {rendered}"
    );
}

#[tokio::test]
async fn a_session_without_a_wait_shows_no_quota_row() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));

    let rendered = page(&host).await;

    assert!(!rendered.contains("Waiting for"), "{rendered}");
}
