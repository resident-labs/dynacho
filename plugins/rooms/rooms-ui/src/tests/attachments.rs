use dyna_room::time::Clock;
use dyna_room::types::AttachmentRef;
use nacho_contracts::ui::{ImageFit, UiActionReq};
use serde_json::json;

use super::room_feed::{NOW_MS, owner_entry, row_with};
use super::*;
use crate::ui_feed;

fn sample_image(id: &str, name: &str) -> AttachmentRef {
    AttachmentRef {
        id: id.to_owned(),
        name: name.to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 2048,
    }
}

fn sample_pdf(id: &str, name: &str) -> AttachmentRef {
    AttachmentRef {
        id: id.to_owned(),
        name: name.to_owned(),
        mime_type: "application/pdf".to_owned(),
        size_bytes: 1_572_864,
    }
}

#[test]
fn feed_renders_single_image_and_file_card_with_media_viewer_action() {
    let mut entry = owner_entry(1, NOW_MS, Vec::new());
    entry.attachments = vec![
        sample_image("att_img1", "plot.png"),
        sample_pdf("att_doc1", "report.pdf"),
    ];
    entry.post.attachments = entry.attachments.clone();
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let rows = ui_feed::build(&[entry], &[], clock);
    let (_, raw) = row_with(&rows, "post 1");
    assert!(raw.contains("/files/att_img1"));
    assert!(raw.contains("/files/att_doc1"));
    assert!(raw.contains("\"service\":\"service.media_viewer\""));
    assert!(raw.contains("\"action_id\":\"open\""));
    assert!(raw.contains("\"max_width\":420"));
    assert!(!raw.contains("\"width\":420"));
    assert!(!raw.contains("\"height\":300"));
    assert!(raw.contains(&serde_json::to_string(&ImageFit::Contain).unwrap()));
    assert!(raw.contains(&format!("\"timestamp\":\"{}\"", clock.stamp(NOW_MS))));
    assert!(raw.contains("\"PDF\""));
    assert!(raw.contains("report.pdf"));
    assert!(raw.contains("1.5 MB"));
}

#[test]
fn feed_renders_multi_image_strip_with_grid_dimensions() {
    let mut entry = owner_entry(2, NOW_MS, Vec::new());
    entry.attachments = vec![
        sample_image("att_a", "a.png"),
        sample_image("att_b", "b.png"),
    ];
    entry.post.attachments = entry.attachments.clone();
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let rows = ui_feed::build(&[entry], &[], clock);
    let (_, raw) = row_with(&rows, "att_a");
    assert!(raw.contains("\"width\":200"));
    assert!(raw.contains("\"height\":150"));
    assert!(raw.contains(&serde_json::to_string(&ImageFit::Cover).unwrap()));
    assert!(raw.contains("\"initial\":0"));
    assert!(raw.contains("\"initial\":1"));
}

#[tokio::test]
async fn composer_post_text_and_dm_forward_attachments_without_text() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = created.room.id.clone();
    let root_id = created.root_session.id.clone();
    host.set_selection(Some(room_id.as_str()), Some(root_id.as_str()));

    let att = sample_image("att_up1", "shot.png");
    let feed_req = UiActionReq {
        surface_id: "s".to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        action_id: "rooms.post_text".to_owned(),
        payload: json!({ "text": "", "attachments": [att] }),
    };
    let feed_res = crate::ui::handle_action(&host, feed_req).await;
    assert!(feed_res.ok, "{:?}", feed_res.message);

    let dm_req = UiActionReq {
        surface_id: "s".to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        action_id: "rooms.post_dm".to_owned(),
        payload: json!({ "text": "", "attachments": [sample_pdf("att_up2", "spec.pdf")] }),
    };
    let dm_res = crate::ui::handle_action(&host, dm_req).await;
    assert!(dm_res.ok, "{:?}", dm_res.message);

    let feed = rooms::read_feed(&host, &room_id, 0, None).await.unwrap();
    assert_eq!(feed.len(), 2);
    assert_eq!(feed[0].attachments.len(), 1);
    assert_eq!(feed[0].attachments[0].id, "att_up1");
    assert_eq!(feed[1].attachments.len(), 1);
    assert_eq!(feed[1].attachments[0].id, "att_up2");
}
