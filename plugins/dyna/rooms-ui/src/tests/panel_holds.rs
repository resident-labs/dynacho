use super::session_panel::{act, find, open_panel, page};
use super::*;

async fn lead_with_children(host: &FakeHost, children: usize) -> (String, String) {
    let created = setup_room(host).await;
    let room_id = created.room.id.clone();
    let lead = start_child(host, &room_id, "lead", &created.root_session.id).await;
    for idx in 0..children {
        let name = format!("worker-{idx}");
        let _ = start_child(host, &room_id, &name, &lead.session.id).await;
    }
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    open_panel(host);
    (room_id, lead.session.id)
}

fn row_text(page: &Value, id: &str) -> (Value, Value) {
    let left = &find(page, "id", id).unwrap()["children"][0]["children"];
    (left[1]["value"].clone(), left[2]["value"].clone())
}

#[tokio::test]
async fn child_sessions_row_shows_open_children_count() {
    let host = FakeHost::default();
    let _ = lead_with_children(&host, 3).await;
    let rendered = page(&host).await;
    let children = row_text(&rendered, "dyna.rooms.holds.child-sessions");
    assert_eq!(children, (json!("Child sessions"), json!("3")));
}

#[tokio::test]
async fn closing_the_panel_closes_its_hold_modal() {
    let host = FakeHost::default();
    let _ = lead_with_children(&host, 1).await;
    let _ = act(
        &host,
        "rooms.open_hold_modal",
        json!({ "kind": "child_sessions" }),
    )
    .await;
    assert!(
        page(&host)
            .await
            .to_string()
            .contains("dyna.rooms.hold-modal")
    );
    let res = act(&host, "rooms.toggle_panel", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    let text = page(&host).await.to_string();
    assert!(!text.contains("dyna.rooms.hold-modal"));
    assert!(!text.contains("dyna.rooms.panel-scroll"));
}

#[tokio::test]
async fn details_panel_renders_room_details_slot_providers_with_room_and_session() {
    let host = FakeHost {
        services: Some(Box::new(|service, method, input| {
            if service == crate::ui::UI_SHELL && method == "list_extensions" {
                return Some(Ok(json!({
                    "slot_providers": [
                        {
                            "id": "test.details",
                            "plugin_id": "test.plugin",
                            "service": "service.test_details",
                            "slot": crate::panel::render::SLOT_ROOM_DETAILS,
                            "priority": 10
                        }
                    ]
                })));
            }
            if service == "service.test_details"
                && method == "render_ui"
                && input["slot"] == crate::panel::render::SLOT_ROOM_DETAILS
            {
                let room = input["room_id"].as_str().unwrap_or_default();
                let session = input["session_id"].as_str().unwrap_or_default();
                return Some(Ok(encode(&nacho_contracts::ui::UiSurface {
                    id: "test.details".to_owned(),
                    plugin_id: "test.plugin".to_owned(),
                    service: "service.test_details".to_owned(),
                    priority: 10,
                    root: nacho_contracts::ui::UiNode::Text {
                        value: format!("section:{room}:{session}"),
                        tone: nacho_contracts::ui::UiTone::Default,
                        bold: false,
                    },
                })
                .unwrap()));
            }
            None
        })),
        ..FakeHost::default()
    };
    let (room_id, lead_id) = lead_with_children(&host, 1).await;
    let rendered = page(&host).await;
    let scroll = find(&rendered, "id", "dyna.rooms.panel-scroll").unwrap();
    let children = scroll["children"].as_array().unwrap();
    assert_eq!(children.len(), 2);
    assert!(children[0].to_string().contains("Holds"));
    assert!(
        children[1]
            .to_string()
            .contains(&format!("section:{room_id}:{lead_id}"))
    );
}
