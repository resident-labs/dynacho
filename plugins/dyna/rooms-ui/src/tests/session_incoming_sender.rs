use dyna_room::api::RoomTree;
use dyna_room::render::{InputFrame, frame_principal, frame_reply, render_input, surface_label};
use dyna_room::types::{Conversation, CrossRoomSource, PostCreated, ReplyChannel};
use nacho_contracts::ui::{UiNode, UiSurface, UiTone};

use crate::ui_identity;

use super::session_chat::event;
use super::*;

fn framed_post(
    sender: &str,
    surface: Surface,
    reply: ReplyChannel,
    post: PostCreated,
) -> String {
    let tree = RoomTree::default();
    let frame = InputFrame {
        sender: sender.to_owned(),
        surface: surface_label(surface).to_owned(),
        reroute: None,
        reply: frame_reply(&tree, "worker", &reply),
    };
    render_input(&frame, &post)
}

fn plain_post(text: &str) -> PostCreated {
    PostCreated {
        text: text.to_owned(),
        home: Conversation::Feed,
        mentions: Vec::new(),
        context: String::new(),
        spoken: false,
        source: None,
        hook: String::new(),
        attachments: Vec::new(),
    }
}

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

fn find_rich_text<'a>(node: &'a UiNode, value: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::RichText { value: v, .. } if v == value => Some(node),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Collapsible { children, .. } => {
            children.iter().find_map(|child| find_rich_text(child, value))
        }
        _ => None,
    }
}

async fn render_worker(events: impl FnOnce(&str) -> Vec<Value>) -> (String, UiSurface, String) {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "platform-lead", &created.root_session.id).await;
    let worker = start_child(&host, room_id, "session-chat-worker", &lead.session.id).await;
    let sid = worker.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = events(&sid);
    let value = owner_call(&host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let raw = serde_json::to_string(&surface).unwrap();
    (sid, surface, raw)
}

#[tokio::test]
async fn incoming_session_brief_collapses_with_show_more_while_short_mention_stays_inline() {
    let long_brief = concat!(
        "Prepare the incoming-sender layout comparison before changing any parser or renderer code.\n\n",
        "- Check narrow wrapping against `/workspace/packages/rooms-ui/src/chat/events/incoming_sender_layout_verification_fixture.rs`\n",
        "- Reference manifest: https://example.internal/artifacts/2026-12/session-input-sender-mocks/long-unbroken-segment-check/manifest.json"
    );
    let long_input = framed_post(
        "your parent \"platform-lead\"",
        Surface::Session,
        ReplyChannel::none(),
        plain_post(long_brief),
    );
    let short_mention = framed_post(
        "\"tools-chat-visual-reviewer\"",
        Surface::Feed,
        ReplyChannel::none(),
        plain_post("Ready to inspect the 540px light and dark captures."),
    );
    let owner_dm = framed_post(
        &frame_principal(&RoomTree::default(), "worker", &Principal::Owner),
        Surface::Dm,
        ReplyChannel::none(),
        plain_post("Start with two distinct layouts."),
    );
    let engine_notice = framed_post(
        "the Dyna engine",
        Surface::Engine,
        ReplyChannel::none(),
        plain_post("Workspace ready"),
    );

    let (sid, surface, raw) = render_worker(|sid| {
        vec![
            event(1, sid, "user_message", json!({ "content": long_input })),
            event(2, sid, "user_message", json!({ "content": short_mention })),
            event(3, sid, "user_message", json!({ "content": engine_notice })),
            event(4, sid, "user_message", json!({ "content": owner_dm })),
            event(
                5,
                sid,
                "assistant_message",
                json!({ "content": "On it." }),
            ),
        ]
    })
    .await;

    assert!(!raw.contains("[Dyna] From"));
    assert_eq!(raw.matches("\"user_bubble\"").count(), 1);
    assert!(raw.contains("\"value\":\"Engine · Workspace ready\""));

    // Both incoming sender names use normal theme foreground (color: None, tone: Default).
    for sender in ["platform-lead", "tools-chat-visual-reviewer"] {
        let UiNode::RichText {
            tone,
            bold,
            color,
            ..
        } = find_rich_text(&surface.root, sender).unwrap()
        else {
            unreachable!();
        };
        assert_eq!(*tone, UiTone::Default);
        assert!(*bold);
        assert_eq!(*color, None);
        // Shared 22px Feed tile retains the sender's OKLab hue.
        assert!(raw.contains(&ui_identity::color(sender)));
    }

    // Long Surface::Session uses neutral "Session message" cue and native Collapsible with "Show more".
    assert_eq!(raw.matches("\"value\":\"Session message\"").count(), 1);
    let disclosure_id = format!("session-input-{sid}-1");
    let UiNode::Collapsible {
        title,
        subtitle,
        trailing,
        default_open,
        children,
        ..
    } = find_collapsible(&surface.root, &disclosure_id).unwrap()
    else {
        unreachable!();
    };
    assert!(title.starts_with("Prepare the incoming-sender layout comparison"));
    assert_eq!(subtitle, &None);
    assert_eq!(trailing.as_deref(), Some("Show more"));
    assert!(!default_open);
    let expanded_raw = serde_json::to_string(children).unwrap();
    assert!(expanded_raw.contains("incoming_sender_layout_verification_fixture.rs"));
    assert!(expanded_raw.contains("long-unbroken-segment-check/manifest.json"));

    // Short Feed mention is inline (no collapsible) and has no extra delivery label.
    assert!(find_collapsible(&surface.root, &format!("session-input-{sid}-2")).is_none());
    assert!(raw.contains("Ready to inspect the 540px light and dark captures."));

    // Transcript order preserved.
    let pos_brief = raw.find(&disclosure_id).unwrap();
    let pos_mention = raw.find("tools-chat-visual-reviewer").unwrap();
    let pos_engine = raw.find("Engine · Workspace ready").unwrap();
    let pos_owner = raw.find("Start with two distinct layouts.").unwrap();
    let pos_assistant = raw.find("On it.").unwrap();
    assert!(
        pos_brief < pos_mention
            && pos_mention < pos_engine
            && pos_engine < pos_owner
            && pos_owner < pos_assistant
    );
}

#[tokio::test]
async fn short_session_delivery_stays_inline_with_neutral_cue() {
    let short_result = framed_post(
        "your child \"helper\"",
        Surface::Session,
        ReplyChannel::none(),
        plain_post("Done."),
    );
    let (sid, surface, raw) = render_worker(|sid| {
        vec![event(
            1,
            sid,
            "user_message",
            json!({ "content": short_result }),
        )]
    })
    .await;

    assert!(find_collapsible(&surface.root, &format!("session-input-{sid}-1")).is_none());
    assert!(raw.contains("\"value\":\"helper\""));
    assert!(raw.contains("\"value\":\"Session message\""));
    assert!(raw.contains("Done."));
    assert!(!raw.contains("Show more"));
}

#[tokio::test]
async fn root_face_applies_only_when_unambiguous_and_remote_or_historical_use_unambiguous_names() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));

    let from_root_parent = framed_post(
        "your parent \"root\"",
        Surface::Feed,
        ReplyChannel::none(),
        plain_post("from root parent"),
    );
    let from_child_named_root = framed_post(
        "your child \"root\"",
        Surface::Feed,
        ReplyChannel::none(),
        plain_post("from child named root"),
    );
    let from_historical = framed_post(
        "\"retired-worker\"",
        Surface::Feed,
        ReplyChannel::none(),
        plain_post("historical ping"),
    );
    let from_sibling = framed_post(
        "your sibling ops:release-lead",
        Surface::Feed,
        ReplyChannel::none(),
        PostCreated {
            source: Some(CrossRoomSource {
                room: "r2".to_owned(),
                room_name: "ops".to_owned(),
                session_name: "release-lead".to_owned(),
            }),
            ..plain_post("cross-room check")
        },
    );
    let from_service = framed_post(
        "service github",
        Surface::Service,
        ReplyChannel::none(),
        plain_post("PR opened"),
    );
    let from_subscription = framed_post(
        "the script of subscription pr-watch",
        Surface::Feed,
        ReplyChannel::none(),
        PostCreated {
            hook: "pr-watch".to_owned(),
            ..plain_post("CI passed")
        },
    );
    let from_empty_session = framed_post(
        "\"\"",
        Surface::Feed,
        ReplyChannel::none(),
        plain_post("nameless"),
    );
    let legacy_unframed = "legacy local owner message";

    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": from_root_parent })),
        event(
            2,
            &sid,
            "user_message",
            json!({ "content": from_child_named_root }),
        ),
        event(3, &sid, "user_message", json!({ "content": from_historical })),
        event(4, &sid, "user_message", json!({ "content": from_sibling })),
        event(5, &sid, "user_message", json!({ "content": from_service })),
        event(
            6,
            &sid,
            "user_message",
            json!({ "content": from_subscription }),
        ),
        event(
            7,
            &sid,
            "user_message",
            json!({ "content": from_empty_session }),
        ),
        event(8, &sid, "user_message", json!({ "content": legacy_unframed })),
    ];

    let value = owner_call(&host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let raw = serde_json::to_string(&surface).unwrap();

    // Only legacy_unframed uses user_bubble.
    assert_eq!(raw.matches("\"user_bubble\"").count(), 1);
    assert!(raw.contains("legacy local owner message"));

    // Unambiguous root parent gets Face::Root ("box" icon), while child named "root" gets Face::Hue.
    assert_eq!(raw.matches("\"name\":\"box\"").count(), 1);
    assert!(raw.contains(&ui_identity::color("root")));

    // Historical, cross-room sibling, service, subscription, and empty session all have unambiguous labels.
    assert!(find_rich_text(&surface.root, "retired-worker").is_some());
    assert!(find_rich_text(&surface.root, "ops:release-lead").is_some());
    assert!(find_rich_text(&surface.root, "service github").is_some());
    assert!(find_rich_text(&surface.root, "subscription pr-watch").is_some());
    assert!(find_rich_text(&surface.root, "Former session").is_some());
    assert!(raw.contains(&ui_identity::color("ops:release-lead")));
}
