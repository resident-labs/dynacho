use super::*;

use nacho_contracts::ui::{
    AnimationEasing, AnimationKind, ButtonVariant, DropdownItem, DropdownTriggerStyle, MenuDivider,
    MenuPlacement, UiActionRes, UiNode, UiSurface,
};

fn find_composer(node: &UiNode) -> Option<&UiNode> {
    match node {
        UiNode::Composer { .. } => Some(node),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Collapsible { children, .. } => children.iter().find_map(find_composer),
        _ => None,
    }
}

async fn render_slot(host: &FakeHost, slot: &str) -> UiSurface {
    let value = owner_call(host, "render_ui", json!({ "slot": slot }))
        .await
        .unwrap();
    decode(value).unwrap()
}

fn host_with_profiles(profiles: Value) -> FakeHost {
    FakeHost {
        services: Some(Box::new(move |service, method, _| {
            (service == PROFILES_SERVICE && method == "list").then(|| Ok(profiles.clone()))
        })),
        ..FakeHost::default()
    }
}

async fn set_profile_action(host: &FakeHost, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.rooms.session-view",
        "plugin_id": ID,
        "service": SERVICE,
        "action_id": "rooms.set_profile",
        "payload": payload,
    });
    decode(owner_call(host, "ui_action", req).await.unwrap()).unwrap()
}

fn composer_bottom_left(surface: &UiSurface) -> &[UiNode] {
    let UiNode::Composer { bottom_left, .. } = find_composer(&surface.root).unwrap() else {
        panic!("expected composer");
    };
    bottom_left
}

#[tokio::test]
async fn open_session_composer_renders_profile_picker_dropdown() {
    let host = host_with_profiles(json!({
        "profiles": [
            { "name": "test", "model": "claude-sonnet-4-5" },
            { "name": "neon", "model": "" }
        ]
    }));
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    host.set_selection(Some(room_id), Some(root_id));

    let surface = render_slot(&host, "dyna_rooms_session").await;
    let bottom_left = composer_bottom_left(&surface);
    assert_eq!(bottom_left.len(), 2);
    let UiNode::Dropdown {
        id,
        label,
        icon,
        variant,
        trigger_style,
        placement,
        menu_animation,
        items,
        ..
    } = &bottom_left[0]
    else {
        panic!("expected profile dropdown in bottom_left");
    };
    assert_eq!(*id, format!("dyna.rooms.session-profile.{root_id}"));
    assert_eq!(label, "test");
    assert_eq!(icon.as_deref(), Some("sparkles"));
    assert_eq!(*variant, ButtonVariant::Ghost);
    assert_eq!(*trigger_style, DropdownTriggerStyle::Default);
    assert_eq!(*placement, MenuPlacement::Top);
    let anim = menu_animation.as_ref().unwrap();
    assert_eq!(anim.kind, AnimationKind::SlideDown);
    assert_eq!(anim.duration_ms, 130);
    assert_eq!(anim.easing, AnimationEasing::EaseOut);
    assert!(!anim.repeat);
    assert!(!anim.live);
    assert_picker_items(items, room_id, root_id);
}

fn assert_picker_items(items: &[DropdownItem], room_id: &str, session_id: &str) {
    assert_eq!(items.len(), 3);
    assert_profile_entry(&items[0], room_id, session_id);
    assert_eq!(items[1].label, "neon");
    assert_eq!(items[1].subtitle, None);
    assert!(!items[1].active);
    assert_configure_entry(&items[2], session_id);
}

fn assert_profile_entry(item: &DropdownItem, room_id: &str, session_id: &str) {
    assert_eq!(
        item.id,
        format!("dyna.rooms.session-profile.{session_id}.test")
    );
    assert_eq!(item.label, "test");
    assert_eq!(item.subtitle.as_deref(), Some("claude-sonnet-4-5"));
    assert!(item.active);
    assert_eq!(item.service, SERVICE);
    assert_eq!(item.plugin_id, ID);
    assert_eq!(item.action_id, "rooms.set_profile");
    assert_eq!(
        item.payload,
        json!({ "room_id": room_id, "session_id": session_id, "profile": "test" })
    );
}

fn assert_configure_entry(item: &DropdownItem, session_id: &str) {
    assert_eq!(
        item.id,
        format!("dyna.rooms.session-profile.{session_id}.configure")
    );
    assert_eq!(item.label, "Configure profiles...");
    assert_eq!(item.icon.as_deref(), Some("sliders-horizontal"));
    assert_eq!(item.divider, MenuDivider::Before);
    assert_eq!(item.service, "service.dyna_ui");
    assert_eq!(item.plugin_id, ID);
    assert_eq!(item.action_id, "ui.set_settings_tab");
    assert_eq!(item.payload, json!({ "tab": "profiles" }));
}

#[tokio::test]
async fn profile_picker_degrades_gracefully_when_profiles_service_unavailable() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    host.set_selection(Some(&created.room.id), Some(&created.root_session.id));

    let surface = render_slot(&host, "dyna_rooms_session").await;
    let bottom_left = composer_bottom_left(&surface);
    assert_eq!(bottom_left.len(), 2);
    let UiNode::Dropdown { items, .. } = &bottom_left[0] else {
        panic!("expected profile dropdown");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].label, "Configure profiles...");
    assert_eq!(items[0].divider, MenuDivider::None);
}

#[tokio::test]
async fn set_profile_action_updates_session_profile_and_rejects_empty_fields() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;

    let bad = set_profile_action(
        &host,
        json!({ "room_id": room_id, "session_id": lead.session.id, "profile": "  " }),
    )
    .await;
    assert!(!bad.ok);

    let res = set_profile_action(
        &host,
        json!({ "room_id": room_id, "session_id": lead.session.id, "profile": "neon" }),
    )
    .await;
    assert!(res.ok, "{:?}", res.message);
    let sessions = rooms::list_sessions(&host, room_id).await.unwrap().sessions;
    let updated = sessions
        .iter()
        .find(|s| s.session.id == lead.session.id)
        .unwrap();
    assert_eq!(updated.session.profile, "neon");
}

#[tokio::test]
async fn room_feed_composer_has_empty_bottom_left() {
    let host = host_with_profiles(json!({
        "profiles": [{ "name": "test", "model": "claude-sonnet-4-5" }]
    }));
    let created = setup_room(&host).await;
    host.set_selection(Some(&created.room.id), None);

    let surface = render_slot(&host, "dyna_rooms_main").await;
    assert!(composer_bottom_left(&surface).is_empty());
}

#[tokio::test]
async fn closed_session_composer_has_empty_bottom_left() {
    let host = host_with_profiles(json!({
        "profiles": [{ "name": "test", "model": "claude-sonnet-4-5" }]
    }));
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let worker = start_child(&host, room_id, "worker", &created.root_session.id).await;
    owner_call(
        &host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": worker.session.id }),
    )
    .await
    .unwrap();
    host.set_selection(Some(room_id), Some(&worker.session.id));

    let surface = render_slot(&host, "dyna_rooms_session").await;
    assert!(composer_bottom_left(&surface).is_empty());
}

#[tokio::test]
async fn set_runtime_action_updates_and_clears_session_runtime() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    host.set_selection(Some(room_id), Some(root_id));

    let res = crate::tests::session_panel::act(
        &host,
        "rooms.set_runtime",
        json!({ "room_id": room_id, "session_id": root_id, "runtime": "cloudflare" }),
    )
    .await;
    assert!(res.ok, "{:?}", res.message);

    let surface = render_slot(&host, "dyna_rooms_session").await;
    let bottom_left = composer_bottom_left(&surface);
    let UiNode::Dropdown { label, .. } = &bottom_left[1] else {
        panic!("expected runtime dropdown");
    };
    assert_eq!(label, "Cloudflare");

    let cleared = crate::tests::session_panel::act(
        &host,
        "rooms.set_runtime",
        json!({ "room_id": room_id, "session_id": root_id, "runtime": null }),
    )
    .await;
    assert!(cleared.ok, "{:?}", cleared.message);
}

#[tokio::test]
async fn runtime_picker_displays_real_thread_runtime_after_global_default_changes() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    host.set_selection(Some(room_id), Some(root_id));

    let before = render_slot(&host, "dyna_rooms_session").await;
    let UiNode::Dropdown { label, .. } = &composer_bottom_left(&before)[1] else {
        panic!("expected runtime dropdown");
    };
    assert_eq!(label, "Local");

    host.call(
        services::RUNTIMES,
        "set_default",
        json!({ "runtime_id": "cloudflare" }),
    )
    .await
    .unwrap();

    let after = render_slot(&host, "dyna_rooms_session").await;
    let UiNode::Dropdown { label, .. } = &composer_bottom_left(&after)[1] else {
        panic!("expected runtime dropdown");
    };
    assert_eq!(label, "Local");
}

#[tokio::test]
async fn runtime_picker_shows_unavailable_when_assigned_cloudflare_is_disabled() {
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &host,
            "create_room",
            json!({ "name": "cf-disabled", "root_profile": "haiku", "runtime": "cloudflare" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    host.set_selection(Some(room_id), Some(root_id));

    host.call(
        services::RUNTIMES,
        "set_cf_enabled",
        json!({ "enabled": false }),
    )
    .await
    .unwrap();

    let surface = render_slot(&host, "dyna_rooms_session").await;
    let UiNode::Dropdown { label, .. } = &composer_bottom_left(&surface)[1] else {
        panic!("expected runtime dropdown");
    };
    assert_eq!(label, "cloudflare (unavailable)");
}
