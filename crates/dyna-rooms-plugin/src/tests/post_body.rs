use nacho_contracts::ui::UiNode;

use super::session_chat::{event, page};
use super::*;
use crate::chat::nodes::hard_breaks;

fn markdown(id: &str, content: &str) -> String {
    let node = UiNode::Markdown {
        id: id.to_owned(),
        content: content.to_owned(),
        stream_smooth: false,
    };
    serde_json::to_string(&node).unwrap()
}

#[test]
fn each_single_newline_is_a_line_break() {
    assert_eq!(hard_breaks("one\ntwo\nthree"), "one  \ntwo  \nthree");
}

#[test]
fn blank_lines_and_fenced_blocks_keep_their_newlines() {
    let text = "intro\n\n```\nfn a() {}\nfn b() {}\n```\nafter";
    assert_eq!(hard_breaks(text), text);
}

#[test]
fn a_forwarded_quote_keeps_its_lines() {
    assert_eq!(
        hard_breaks("> **Forwarded from lead** · Dec 1, 03:37 UTC\n>\n> one\n> two\n\nnote"),
        "> **Forwarded from lead** · Dec 1, 03:37 UTC  \n>  \n> one  \n> two\n\nnote"
    );
}

#[tokio::test]
async fn a_three_line_post_shows_three_lines_in_the_feed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    host.set_selection(Some(room_id.as_str()), None);
    let post = json!({ "room_id": room_id, "text": "one\ntwo\nthree" });
    owner_call(&state, &host, "owner_post", post).await.unwrap();
    let view = owner_call(
        &state,
        &host,
        "render_ui",
        json!({ "slot": "dyna_rooms_main" }),
    )
    .await
    .unwrap();
    let rendered = serde_json::to_string(&view).unwrap();
    assert!(
        rendered.contains("\"content\":\"one  \\ntwo  \\nthree\""),
        "{rendered}"
    );
}

#[tokio::test]
async fn an_owner_post_on_a_session_page_is_markdown_in_its_bubble() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let text = "> **Forwarded from lead** · Dec 1, 03:37 UTC\n>\n> stub reply\n\nis this right?";
    let message = event(
        9,
        &lead.session.id,
        "user_message",
        json!({ "content": text }),
    );
    *host.session_events.lock().unwrap() = vec![message];
    let rendered = page(&state, &host).await;
    assert!(
        rendered.contains(&markdown("user-9", &hard_breaks(text))),
        "{rendered}"
    );
    assert!(!rendered.contains("selectable_text"));
}
