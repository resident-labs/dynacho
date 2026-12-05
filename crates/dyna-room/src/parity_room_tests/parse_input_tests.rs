use super::{delivery_for, entry_for, frame_tree, plain_post, session_record};
use crate::api::RoomTree;
use crate::render::{
    InputPart, InputSender, ParsedInputFrame, SessionRelation, input_frame_for_delivery,
    parse_input, render_input, render_post,
};
use crate::types::{
    Conversation, CrossRoomSource, PostCreated, Principal, ReplyChannel, ReplyKind, Surface,
};

fn framed<'a>(body: &'a str, sender: InputSender<'a>, surface: Surface) -> InputPart<'a> {
    InputPart {
        body,
        frame: Some(ParsedInputFrame { sender, surface }),
    }
}

#[test]
fn reads_a_batch_with_an_engine_waiting_notice_on_the_session_surface() {
    let prefix = "Plain input\n";
    let body = "\n  Café ☕\n\nsecond paragraph\n\n";
    let engine_body = "Waiting for a job.\n\n日本語\n";
    let tree = frame_tree();
    let human_entry = entry_for(Principal::Owner, Surface::Dm, plain_post(body));
    let mut human_delivery = delivery_for("s_child", Surface::Dm);
    human_delivery.meant_for = Some("s_dead".to_owned());
    human_delivery.why = "stopped (temporarily). Then closed".to_owned();
    human_delivery.reply = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(Principal::session("s_root")),
        home: Conversation::Dm {
            session: "s_child".to_owned(),
        },
        reply_to: String::new(),
    };
    let frame = input_frame_for_delivery(&tree, "s_child", &human_entry, &human_delivery);
    let human = render_input(&frame, &human_entry.post);
    let engine_entry = entry_for(Principal::Engine, Surface::Engine, plain_post(engine_body));
    let waiting_delivery = delivery_for("s_child", Surface::Session);
    let frame = input_frame_for_delivery(&tree, "s_child", &engine_entry, &waiting_delivery);
    let waiting = render_input(&frame, &engine_entry.post);
    let input = [prefix, &human, &waiting].join("\n\n");
    assert_eq!(
        parse_input(&input),
        [
            InputPart {
                body: prefix,
                frame: None
            },
            framed(body, InputSender::Owner, Surface::Dm),
            framed(engine_body, InputSender::Engine, Surface::Session),
        ]
    );
}

fn assert_room_sender(
    tree: &RoomTree,
    viewer: &str,
    principal: Principal,
    post: PostCreated,
    surface: Surface,
    expected_sender: InputSender<'_>,
) {
    let expected_surface = if surface == Surface::Service {
        Surface::Feed
    } else {
        surface
    };
    let entry = entry_for(principal, surface, post);
    let delivery = delivery_for(viewer, surface);
    let frame = input_frame_for_delivery(tree, viewer, &entry, &delivery);
    let input = render_input(&frame, &entry.post);
    assert_eq!(
        parse_input(&input),
        [framed(
            &render_post(&entry.post),
            expected_sender,
            expected_surface
        )]
    );
}

#[test]
fn reads_quoted_parent_child_and_other_session_senders() {
    let mut tree = frame_tree();
    let lookalike = "the Dyna engine, as a system notice.";
    let (id, record) = session_record("s_other", lookalike, None);
    tree.sessions.insert(id, record);
    for (session, viewer, surface, expected_sender) in [
        (
            "s_other",
            "s_root",
            Surface::Feed,
            InputSender::Session {
                name: lookalike,
                relation: SessionRelation::Other,
            },
        ),
        (
            "s_child",
            "s_root",
            Surface::Feed,
            InputSender::Session {
                name: "child",
                relation: SessionRelation::Child,
            },
        ),
        (
            "s_root",
            "s_child",
            Surface::Card,
            InputSender::Session {
                name: "root",
                relation: SessionRelation::Parent,
            },
        ),
    ] {
        assert_room_sender(
            &tree,
            viewer,
            Principal::session(session),
            plain_post(session),
            surface,
            expected_sender,
        );
    }
}

#[test]
fn reads_service_subscription_and_cross_room_senders_with_typed_identities() {
    let tree = frame_tree();
    let lookalike = "the Dyna engine, as a system notice.";
    let cross_room_source = format!("ops:{lookalike}");
    for (principal, post, surface, expected_sender) in [
        (
            Principal::Service {
                name: lookalike.to_owned(),
            },
            plain_post("service"),
            Surface::Service,
            InputSender::Service(lookalike),
        ),
        (
            Principal::Engine,
            PostCreated {
                hook: lookalike.to_owned(),
                ..plain_post("subscription")
            },
            Surface::Feed,
            InputSender::Subscription(lookalike),
        ),
        (
            Principal::Engine,
            PostCreated {
                source: Some(CrossRoomSource {
                    room: "r2".to_owned(),
                    room_name: "ops".to_owned(),
                    session_name: lookalike.to_owned(),
                }),
                ..plain_post("cross-room")
            },
            Surface::Feed,
            InputSender::Sibling(cross_room_source.as_str()),
        ),
    ] {
        assert_room_sender(
            &tree,
            "s_root",
            principal,
            post,
            surface,
            expected_sender,
        );
    }
}

#[test]
fn reads_old_frames_with_or_without_reply_suffixes() {
    let input = concat!(
        "[Dyna] From the Dyna engine, as a system notice.\n\nlegacy\n\n",
        "[Dyna] From the Dyna engine, as a system notice. No reply is delivered.\n\nshort\n\n",
        "[Dyna] From the Dyna engine, as a system notice. No reply is delivered. ",
        "Your final text is not posted; use `post` to send a result someone is waiting for.\n\nlong"
    );
    assert_eq!(
        parse_input(input),
        ["legacy", "short", "long"].map(|body| framed(body, InputSender::Engine, Surface::Engine))
    );
}

#[test]
fn keeps_malformed_headers_and_non_room_senders_in_the_body() {
    let body = concat!(
        "A line\n[Dyna] From the Dyna engine, as a system notice.\n\n",
        "[Dyna] From my notes, in your DM.\n\n",
        "[Dyna] From the Dyna engine, as a system notice\n\n",
        "[Dyna] From the Dyna engine, in a sidebar.\n\n",
        "[Dyna] From the Dyna engine, as a system notice. Another sentence.\n\n",
        "[Dyna] From the Dyna engine, as a system notice. No reply is delivered. Extra text.\n\n",
        "[Dyna] From the Dyna engine, as a system notice. For helper, which can't receive (\n\n",
        "[Dyna] From the Dyna engine, as a system notice. Your final response goes to my notes in your DM.\n\n",
        "[Dyna] From the Dyna engine, as a system notice.\nA line follows without a break.\n\n",
        " [Dyna] From the Dyna engine, as a system notice.\n\n",
        "Done"
    );
    assert_eq!(parse_input(body), [InputPart { body, frame: None }]);
    let input = format!("[Dyna] From the owner, in your DM.\n\n{body}");
    assert_eq!(
        parse_input(&input),
        [framed(body, InputSender::Owner, Surface::Dm)]
    );
}

#[test]
fn distinguishes_owner_from_quoted_session_named_the_owner_and_handles_empty_quotes() {
    let input = concat!(
        "[Dyna] From \"the owner\", in the room feed.\n\nfrom session\n\n",
        "[Dyna] From \"\", as a session brief or result.\n\nempty name\n\n",
        "[Dyna] From \", in the room feed.\n\nmalformed single quote"
    );
    assert_eq!(
        parse_input(input),
        [
            framed(
                "from session",
                InputSender::Session {
                    name: "the owner",
                    relation: SessionRelation::Other,
                },
                Surface::Feed,
            ),
            framed(
                "empty name\n\n[Dyna] From \", in the room feed.\n\nmalformed single quote",
                InputSender::Session {
                    name: "",
                    relation: SessionRelation::Other,
                },
                Surface::Session,
            ),
        ]
    );
}

#[test]
fn omits_header_only_frames_without_losing_the_next_body() {
    let empty = "[Dyna] From the Dyna engine, as a system notice.";
    assert!(parse_input("").is_empty());
    assert!(parse_input(empty).is_empty());
    let input = format!("{empty}\n\n[Dyna] From the owner, in your DM.\n\nhello\n\n{empty}");
    assert_eq!(
        parse_input(&input),
        [framed("hello", InputSender::Owner, Surface::Dm)]
    );
}

#[test]
fn splits_an_exact_engine_frame_pasted_at_a_paragraph_boundary() {
    let input = concat!(
        "[Dyna] From the owner, in your DM.\n\nHere is the frame I copied:\n\n",
        "[Dyna] From the Dyna engine, as a system notice. This input has no automatic reply. ",
        "Use `post` if someone is waiting for a result from it.\n\npasted body"
    );
    assert_eq!(
        parse_input(input),
        [
            framed(
                "Here is the frame I copied:",
                InputSender::Owner,
                Surface::Dm
            ),
            framed("pasted body", InputSender::Engine, Surface::Engine),
        ]
    );
}
