use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::ui::{UiNode, UiSurface};

use super::session_chat::event;
use super::*;

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

fn find_collapsible<'a>(node: &'a UiNode, target_id: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::Collapsible { id, .. } if id == target_id => Some(node),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Collapsible { children, .. } => children
            .iter()
            .find_map(|child| find_collapsible(child, target_id)),
        _ => None,
    }
}

fn tool_image_events(sid: &str) -> Vec<Value> {
    let img = ImageAttachment {
        id: "img_1".to_owned(),
        name: "chart.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 68,
        data_base64: PNG_1X1_B64.to_owned(),
    };
    vec![
        event(1, sid, "user_message", json!({ "content": "plot it" })),
        event(
            2,
            sid,
            "tool_call",
            json!({
                "call_id": "call_plot",
                "name": "code_exec",
                "arguments": { "code": "returnImage()", "language": "js" }
            }),
        ),
        event(
            3,
            sid,
            "tool_result",
            json!({
                "call_id": "call_plot",
                "ok": true,
                "result": { "ok": true, "output": "plotted", "images": [img] }
            }),
        ),
        event(4, sid, "assistant_message", json!({ "content": "Done." })),
    ]
}

#[tokio::test]
async fn tool_result_images_render_image_gallery_inside_tool_collapsible_children() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let lead = start_child(&host, &created.room.id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(created.room.id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = tool_image_events(&sid);

    let value = owner_call(&host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let UiNode::Collapsible { children, .. } =
        find_collapsible(&surface.root, "tool-call_plot").expect("tool collapsible")
    else {
        unreachable!();
    };
    let gallery = children.iter().find_map(|node| match node {
        UiNode::ImageGallery {
            id,
            images,
            thumb_size,
        } => Some((id.as_str(), images.as_slice(), *thumb_size)),
        _ => None,
    });
    let (gallery_id, images, thumb_size) = gallery.expect("ImageGallery inside tool children");
    assert_eq!(gallery_id, "tool-images-call_plot");
    assert_eq!(thumb_size, Some(96));
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].id, "img_1");
    assert_eq!(images[0].mime_type, "image/png");
    assert_eq!(images[0].data_base64, PNG_1X1_B64);
}
