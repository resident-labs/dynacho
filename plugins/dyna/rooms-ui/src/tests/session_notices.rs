use dyna_room::api::RoomTree;
use dyna_room::handoff::{HandoffMark, HandoffMarkersReq, HandoffMarkersRes, compose_inline};
use dyna_room::render::{InputFrame, frame_principal, frame_reply, render_input, surface_label};
use dyna_room::types::{Conversation, PostCreated, ReplyChannel, ReplyKind};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::ui::{UiNode, UiSurface};

use super::session_chat::{event, page};
use super::*;

fn framed_input(from: Principal, surface: Surface, reply: ReplyChannel, text: &str) -> String {
    let tree = RoomTree::default();
    let frame = InputFrame {
        sender: frame_principal(&tree, "lead", &from),
        surface: surface_label(surface).to_owned(),
        reroute: None,
        reply: frame_reply(&tree, "lead", &reply),
    };
    let post = PostCreated {
        text: text.to_owned(),
        home: Conversation::Feed,
        mentions: Vec::new(),
        context: String::new(),
        spoken: false,
        source: None,
        hook: String::new(),
        attachments: Vec::new(),
    };
    render_input(&frame, &post)
}

fn engine_frame(text: &str) -> String {
    framed_input(
        Principal::Engine,
        Surface::Engine,
        ReplyChannel::none(),
        text,
    )
}

fn owner_dm_frame(text: &str) -> String {
    let reply = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(Principal::Owner),
        home: Conversation::Dm {
            session: "lead".to_owned(),
        },
        reply_to: String::new(),
    };
    framed_input(Principal::Owner, Surface::Dm, reply, text)
}

fn session_feed_frame(name: &str, text: &str) -> String {
    let from = Principal::session(name);
    let reply = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(from.clone()),
        home: Conversation::Feed,
        reply_to: String::new(),
    };
    framed_input(from, Surface::Feed, reply, text)
}

fn sample_image() -> ImageAttachment {
    ImageAttachment {
        id: "img_1".to_owned(),
        name: "shot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 4,
        data_base64: "AAAA".to_owned(),
    }
}

async fn render_session(events: impl FnOnce(&str) -> Vec<Value>) -> (String, UiSurface, String) {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    *host.session_events.lock().unwrap() = events(&sid);
    let value = owner_call(&host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let raw = serde_json::to_string(&surface).unwrap();
    (sid, surface, raw)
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

#[tokio::test]
async fn notice_only_wake_renders_plain_single_line_and_collapsed_multiline_without_bubbles() {
    let body = "Job j9 finished (exit 0)\nstdout line 1\nstdout line 2";
    let single = engine_frame("Box started");
    let multi = engine_frame(body);
    let (sid, surface, raw) = render_session(|sid| {
        vec![
            event(1, sid, "user_message", json!({ "content": single })),
            event(2, sid, "user_message", json!({ "content": multi })),
        ]
    })
    .await;

    assert!(!raw.contains("user_bubble"));
    assert!(raw.contains("\"value\":\"Engine · Box started\""));
    assert!(!raw.contains(&format!("session-notice-{sid}-1-0")));

    let id = format!("session-notice-{sid}-2-0");
    let UiNode::Collapsible {
        title,
        subtitle,
        trailing,
        icon,
        default_open,
        children,
        ..
    } = find_collapsible(&surface.root, &id).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "Engine · Job j9 finished (exit 0)");
    assert_eq!(subtitle, &None);
    assert_eq!(trailing, &None);
    assert_eq!(icon.as_deref(), Some("info"));
    assert!(!default_open);
    assert_eq!(
        children.as_slice(),
        &[UiNode::Code {
            value: body.to_owned(),
            language: None,
        }]
    );
}

#[tokio::test]
async fn mixed_wake_renders_ordered_bubbles_and_distinct_engine_disclosures() {
    let long_heading = format!("Job j10 finished: {}", "arg-segment-".repeat(8));
    let notice_body = format!("{long_heading}\nline 2\nline 3");
    let combined = [
        owner_dm_frame("owner ask"),
        engine_frame("Box started"),
        engine_frame(&notice_body),
        session_feed_frame("rooms-lead", "parent follow-up"),
    ]
    .join("\n\n");
    let (sid, surface, raw) = render_session(|sid| {
        vec![event(
            4,
            sid,
            "user_message",
            json!({ "content": combined }),
        )]
    })
    .await;

    assert!(!raw.contains("[Dyna] From"));
    let pos_owner = raw.find("owner ask").unwrap();
    let pos_box = raw.find("Engine · Box started").unwrap();
    let notice_id = format!("session-notice-{sid}-4-2");
    let pos_multi = raw.find(&notice_id).unwrap();
    let pos_parent = raw.find("parent follow-up").unwrap();
    assert!(pos_owner < pos_box && pos_box < pos_multi && pos_multi < pos_parent);
    assert_eq!(raw.matches("\"user_bubble\"").count(), 1);
    assert!(raw.contains("\"value\":\"rooms-lead\""));

    let UiNode::Collapsible {
        title,
        default_open,
        children,
        ..
    } = find_collapsible(&surface.root, &notice_id).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, &format!("Engine · {long_heading}"));
    assert!(!default_open);
    assert_eq!(
        children.as_slice(),
        &[UiNode::Code {
            value: notice_body,
            language: None,
        }]
    );
}

#[tokio::test]
async fn equal_seq_across_two_sessions_produces_distinct_disclosure_ids() {
    let content = engine_frame("Job done\nfull output");
    let (sid_a, surface_a, _) =
        render_session(|sid| vec![event(3, sid, "user_message", json!({ "content": content }))])
            .await;
    let (sid_b, surface_b, _) =
        render_session(|sid| vec![event(3, sid, "user_message", json!({ "content": content }))])
            .await;

    assert_ne!(sid_a, sid_b);
    let id_a = format!("session-notice-{sid_a}-3-0");
    let id_b = format!("session-notice-{sid_b}-3-0");
    assert_ne!(id_a, id_b);
    assert!(find_collapsible(&surface_a.root, &id_a).is_some());
    assert!(find_collapsible(&surface_b.root, &id_b).is_some());
}

#[tokio::test]
async fn handoff_prefix_splits_before_parsing_engine_and_owner_parts() {
    let mut host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));

    let prefix = "Provider context handoff. Covered session history: seq 1 through 2.\n\
                  Reason: account switch.\n\
                  Selected 1 intact item; omitted 0 items. Historical material is context.";
    let payload_input = [
        engine_frame("Job j3 finished\ndetail line"),
        owner_dm_frame("continue work"),
    ]
    .join("\n\n");
    let (combined, prefix_bytes) = compose_inline(prefix, &payload_input);
    let mark = HandoffMark {
        seq: 5,
        prefix_bytes,
    };
    host.services = Some(Box::new(move |service, method, input| {
        if service != ROOMS_SERVICE || method != "get_handoff_markers" {
            return None;
        }
        let req: HandoffMarkersReq = decode(input.clone()).unwrap();
        let marks = if req.seqs.contains(&5) {
            vec![mark.clone()]
        } else {
            Vec::new()
        };
        Some(encode(&HandoffMarkersRes { marks }))
    }));
    *host.session_events.lock().unwrap() = vec![event(
        5,
        &sid,
        "user_message",
        json!({ "content": combined }),
    )];

    let rendered = page(&host).await;
    let pos_handoff = rendered.find("\"id\":\"handoff-context-5\"").unwrap();
    let pos_notice = rendered
        .find(&format!("\"id\":\"session-notice-{sid}-5-0\""))
        .unwrap();
    let pos_owner = rendered.find("continue work").unwrap();
    assert!(pos_handoff < pos_notice && pos_notice < pos_owner);
    assert!(!rendered.contains("[Dyna] From"));
}

#[tokio::test]
async fn images_render_once_in_mixed_wake_and_are_not_dropped_for_engine_only() {
    let mixed = [
        owner_dm_frame("see [Image: shot.png; ref=img_1]"),
        engine_frame("Job ok\nlog"),
        session_feed_frame("rooms-lead", "second bubble"),
    ]
    .join("\n\n");
    let engine_only = engine_frame("Job ok\nlog");
    let imgs = vec![sample_image()];

    let (_, _, mixed_raw) = render_session(|sid| {
        vec![event(
            1,
            sid,
            "user_message",
            json!({ "content": mixed, "images": imgs }),
        )]
    })
    .await;
    assert_eq!(mixed_raw.matches("\"type\":\"image_gallery\"").count(), 1);
    assert!(mixed_raw.contains("see [shot.png]"));
    assert!(!mixed_raw.contains("ref=img_1"));
    let pos_second = mixed_raw.find("second bubble").unwrap();
    let pos_gallery = mixed_raw.find("\"id\":\"user-imgs-1-images\"").unwrap();
    assert!(pos_second < pos_gallery);
    assert!(!mixed_raw.contains("\"id\":\"user-imgs-1-0\""));
    assert!(!mixed_raw.contains("\"id\":\"user-imgs-1-2\""));

    let (_, _, engine_raw) = render_session(|sid| {
        vec![event(
            2,
            sid,
            "user_message",
            json!({ "content": engine_only, "images": vec![sample_image()] }),
        )]
    })
    .await;
    assert_eq!(engine_raw.matches("\"type\":\"image_gallery\"").count(), 1);
    assert!(engine_raw.contains("\"id\":\"user-imgs-2-images\""));
    assert!(engine_raw.contains("session-notice-"));
}

#[tokio::test]
async fn two_human_parts_render_pooled_images_once_after_both_parts() {
    let combined = [
        owner_dm_frame("first human msg"),
        session_feed_frame("rooms-lead", "second with [Image: shot.png; ref=img_1]"),
    ]
    .join("\n\n");
    let (_, _, raw) = render_session(|sid| {
        vec![event(
            6,
            sid,
            "user_message",
            json!({ "content": combined, "images": vec![sample_image()] }),
        )]
    })
    .await;

    assert_eq!(raw.matches("\"type\":\"image_gallery\"").count(), 1);
    assert!(!raw.contains("\"id\":\"user-imgs-6-0\""));
    assert!(!raw.contains("\"id\":\"user-imgs-6-1\""));
    let pos_first = raw.find("first human msg").unwrap();
    let pos_second = raw.find("second with [shot.png]").unwrap();
    let pos_gallery = raw.find("\"id\":\"user-imgs-6-images\"").unwrap();
    assert!(pos_first < pos_second && pos_second < pos_gallery);
}

#[tokio::test]
async fn mid_turn_user_message_renders_engine_notice_and_pending_draft_stays_bubble() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));

    let mid_turn = engine_frame("Background job done\nexit 0");
    *host.session_events.lock().unwrap() = vec![
        event(
            1,
            &sid,
            "assistant_message",
            json!({ "content": "working" }),
        ),
        event(2, &sid, "user_message", json!({ "content": mid_turn })),
    ];
    let draft = engine_frame("draft text");
    let _ = owner_call(
        &host,
        "owner_dm",
        json!({ "room_id": room_id, "session_id": sid, "text": draft }),
    )
    .await
    .unwrap();

    let rendered = page(&host).await;
    assert!(rendered.contains(&format!("\"id\":\"session-notice-{sid}-2-0\"")));
    assert!(rendered.contains("draft text"));
    assert!(rendered.contains("[Dyna] From the Dyna engine"));
    assert!(rendered.contains("Queued"));
}
