use super::*;

#[tokio::test]
async fn render_ui_handles_empty_rooms() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let header_req = json!({ "slot": "dyna_rooms_main" });

    let ok_meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let empty_surface: nacho_contracts::ui::UiSurface = decode(
        api::dispatch(&state, &host, ok_meta, header_req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(empty_surface.id, "dyna.rooms.main-view");
    assert!(matches!(
        empty_surface.root,
        nacho_contracts::ui::UiNode::Box { ref children, .. } if children.is_empty()
    ));
}

#[tokio::test]
async fn render_ui_renders_header_controls_and_emits_ui_updated() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let _child = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), None);
    let _ = owner_call(&state, &host, "owner_set_paused", json!({ "room_id": room_id, "paused": true }))
        .await
        .unwrap();

    let events = host.events.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ui_updates = events.iter().filter(|(t, _)| t == nacho_contracts::topics::UI_UPDATED).count();
    assert!(ui_updates >= 3);

    let meta = |slot| {
        (
            CallMeta { service: SERVICE, method: "render_ui" },
            json!({ "slot": slot }),
        )
    };
    let (m2, r2) = meta("dyna_rooms_main");
    let header: nacho_contracts::ui::UiSurface =
        decode(api::dispatch(&state, &host, m2, r2).await.unwrap()).unwrap();
    let header_json = serde_json::to_string(&header).unwrap();
    assert!(header_json.contains(&created.room.name));
    assert!(!header_json.contains("Paused"));
    assert!(!header_json.contains("Resume"));
    assert!(!header_json.contains("rooms.set_paused"));
}

#[tokio::test]
async fn ui_action_pauses_a_room() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let req = json!({
        "surface_id": "dyna.rooms.main-view",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": "rooms.set_paused",
        "payload": { "room_id": created.room.id, "paused": true },
    });
    let meta = || CallMeta { service: SERVICE, method: "ui_action" };
    let res: nacho_contracts::ui::UiActionRes =
        decode(api::dispatch(&state, &host, meta(), req).await.unwrap()).unwrap();
    assert!(res.ok, "{:?}", res.message);

    let mut unknown = json!({ "surface_id": "s", "plugin_id": "dyna.rooms", "service": "service.dyna_rooms", "action_id": "nope", "payload": {} });
    unknown["payload"] = json!({});
    let res: nacho_contracts::ui::UiActionRes =
        decode(api::dispatch(&state, &host, meta(), unknown).await.unwrap()).unwrap();
    assert!(!res.ok);
}
