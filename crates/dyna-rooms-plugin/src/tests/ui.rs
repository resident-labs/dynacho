use super::*;

#[tokio::test]
async fn render_ui_gates_caller_and_handles_empty_rooms() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let sidebar_req = json!({ "slot": { "kind": "named", "name": "sidebar_top" } });

    for bad in [None, Some("nacho.ui.registry"), Some("dyna.owner"), Some("evil")] {
        let meta = CallMeta {
            caller: bad,
            service: SERVICE,
            method: "render_ui",
        };
        let err = api::dispatch(&state, &host, meta, sidebar_req.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "caller {bad:?} must be denied");
    }

    let ok_meta = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "render_ui",
    };
    let empty_surface: nacho_contracts::ui::UiSurface = decode(
        api::dispatch(&state, &host, ok_meta, sidebar_req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(empty_surface.id, "dyna.rooms.sidebar-tree");
    assert!(matches!(
        empty_surface.root,
        nacho_contracts::ui::UiNode::Box { ref children, .. } if children.is_empty()
    ));
}

#[tokio::test]
async fn render_ui_renders_sidebar_tree_header_controls_and_emits_ui_updated() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let _child = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    *host.ui_room.lock().unwrap_or_else(|e| e.into_inner()) = Some(room_id.clone());
    let _ = owner_call(&state, &host, "owner_set_paused", json!({ "room_id": room_id, "paused": true }))
        .await
        .unwrap();

    let events = host.events.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ui_updates = events.iter().filter(|(t, _)| t == nacho_contracts::topics::UI_UPDATED).count();
    assert!(ui_updates >= 3);

    let meta = |slot| {
        (
            CallMeta { caller: Some("nacho.ui-registry"), service: SERVICE, method: "render_ui" },
            json!({ "slot": { "kind": "named", "name": slot } }),
        )
    };
    let (m1, r1) = meta("sidebar_top");
    let sidebar: nacho_contracts::ui::UiSurface =
        decode(api::dispatch(&state, &host, m1, r1).await.unwrap()).unwrap();
    let sidebar_json = serde_json::to_string(&sidebar).unwrap();
    assert!(sidebar_json.contains("ui.select_room"));
    assert!(sidebar_json.contains("ui.select_session"));
    assert!(sidebar_json.contains("lead"));
    assert!(sidebar_json.contains("root"));

    let (m2, r2) = meta("header_extra");
    let header: nacho_contracts::ui::UiSurface =
        decode(api::dispatch(&state, &host, m2, r2).await.unwrap()).unwrap();
    let header_json = serde_json::to_string(&header).unwrap();
    assert!(header_json.contains("Paused"));
    assert!(header_json.contains("Resume"));
    assert!(header_json.contains("rooms.set_paused"));
}

#[tokio::test]
async fn ui_action_pauses_a_room_for_the_registry_only() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let req = json!({
        "surface_id": "dyna.rooms.header-controls",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": "rooms.set_paused",
        "payload": { "room_id": created.room.id, "paused": true },
    });
    for bad in [None, Some("dyna.ui"), Some("dyna.owner"), Some("evil")] {
        let meta = CallMeta { caller: bad, service: SERVICE, method: "ui_action" };
        let err = api::dispatch(&state, &host, meta, req.clone()).await.unwrap_err();
        assert_eq!(err.code, "forbidden", "caller {bad:?}");
    }
    let meta = || CallMeta { caller: Some("nacho.ui-registry"), service: SERVICE, method: "ui_action" };
    let res: nacho_contracts::ui::UiActionRes =
        decode(api::dispatch(&state, &host, meta(), req).await.unwrap()).unwrap();
    assert!(res.ok, "{:?}", res.message);

    let mut unknown = json!({ "surface_id": "s", "plugin_id": "dyna.rooms", "service": "service.dyna_rooms", "action_id": "nope", "payload": {} });
    unknown["payload"] = json!({});
    let res: nacho_contracts::ui::UiActionRes =
        decode(api::dispatch(&state, &host, meta(), unknown).await.unwrap()).unwrap();
    assert!(!res.ok);
}
