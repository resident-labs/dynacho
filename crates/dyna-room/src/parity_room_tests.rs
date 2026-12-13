mod parse_input_tests;

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::api::{FeedEntry, RoomTree, SessionBehavior, SessionRecord};
use crate::deliver::{DeliveryInput, Destination, Recipient, final_replies, posts_for_replies};
use crate::render::{
    box_update_notice, input_frame_for_delivery, render_input, render_post, responsibility_name,
    with_continue,
};
use crate::tree::{Node, Tree};
use crate::types::{
    BoxState, BoxWant, Conversation, CrossRoomSource, Delivery, DeliveryState, DeliveryTiming,
    PostCreated, PostEvent, Principal, ReplyChannel, ReplyKind, Responsibility, ResponsibilityKind,
    SessionState, Surface,
};

fn node(id: &str, parent: Option<&str>) -> Node {
    Node {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        host: String::new(),
    }
}

#[test]
fn parity_deliveries_full_table() {
    let tree = Tree::new([
        node("root", None),
        node("parent", Some("root")),
        node("child", Some("parent")),
        node("sibling", Some("parent")),
    ]);
    let owner = Principal::Owner;
    let feed = Conversation::Feed;
    let dm = Conversation::Dm { session: "child".to_owned() };

    let cases = [
        (owner.clone(), Surface::Dm, "child", dm.clone(), "", ReplyKind::Final, ""),
        (owner.clone(), Surface::Card, "child", feed.clone(), "card", ReplyKind::Final, "card"),
        (Principal::session("parent"), Surface::Session, "child", feed.clone(), "", ReplyKind::Final, ""),
        (Principal::session("sibling"), Surface::Feed, "child", feed.clone(), "", ReplyKind::Post, ""),
        (Principal::session("outside"), Surface::Feed, "child", feed.clone(), "", ReplyKind::Post, ""),
        (Principal::Engine, Surface::Engine, "child", feed.clone(), "", ReplyKind::None, ""),
    ];
    for (from, surface, to, home, reply_to, want_kind, want_reply_to) in cases {
        let got = tree.deliveries(&DeliveryInput {
            event_id: "event".to_owned(), seq: 1, from, surface,
            recipients: vec![Recipient { session: to.to_owned(), explicit: true }],
            has_mentions: true, home, reply_to: reply_to.to_owned(), immediate_override: false,
        });
        assert_eq!((got.len(), got[0].reply.kind, got[0].reply.reply_to.as_str(), got[0].wake), (1, want_kind, want_reply_to, true));
    }

    assert!(Tree::new(Vec::new()).deliveries(&DeliveryInput {
        event_id: "e".to_owned(), seq: 1, from: owner.clone(), surface: Surface::Feed,
        recipients: Vec::new(), has_mentions: false, home: feed.clone(), reply_to: String::new(),
        immediate_override: false,
    }).is_empty());
    assert!(tree.deliveries(&DeliveryInput {
        event_id: "e".to_owned(), seq: 1, from: owner, surface: Surface::Feed,
        recipients: Vec::new(), has_mentions: true, home: feed, reply_to: String::new(),
        immediate_override: false,
    }).is_empty());
}

#[test]
fn parity_post_to_others_does_not_answer_owner_and_matches_home() {
    let owner = Principal::Owner;
    let lead = Principal::session("lead");
    let root = Principal::session("root");
    let feed = Conversation::Feed;
    let dm = Conversation::Dm { session: "child".to_owned() };
    let mk_in = |target: Principal, home: Conversation| Delivery {
        seq: 1, to: root.clone(), surface: Surface::Feed,
        reply: ReplyChannel { kind: ReplyKind::Final, target: Some(target), home, reply_to: String::new() },
        wake: true, timing: DeliveryTiming::Immediate, state: DeliveryState::Read, turn: None, meant_for: None, why: String::new(), steered: false, attachment_claimed: Default::default(),
    };
    let inputs = vec![mk_in(owner.clone(), feed.clone())];
    let to_lead = PostEvent {
        id: "to-lead".to_owned(), seq: 2, from: root.clone(),
        post: PostCreated { text: "hi".to_owned(), home: feed.clone(), mentions: vec![lead], context: String::new(), spoken: false, source: None, hook: String::new(), attachments: Vec::new() },
    };
    assert!(posts_for_replies(&inputs, std::slice::from_ref(&to_lead), "root").is_empty());
    let to_owner = PostEvent {
        id: "to-owner".to_owned(), seq: 3, from: root.clone(),
        post: PostCreated { text: "hi".to_owned(), home: feed.clone(), mentions: Vec::new(), context: String::new(), spoken: false, source: None, hook: String::new(), attachments: Vec::new() },
    };
    let got = posts_for_replies(&inputs, &[to_lead, to_owner], "root");
    assert_eq!(got.get(&Destination { target: owner, home: feed.clone() }).map(String::as_str), Some("to-owner"));

    let parent = Principal::session("parent");
    let home_inputs = vec![mk_in(parent.clone(), feed.clone()), mk_in(parent.clone(), dm.clone())];
    let home_posts = vec![
        PostEvent { id: "right".to_owned(), seq: 1, from: Principal::session("child"), post: PostCreated { text: "a".to_owned(), home: feed.clone(), mentions: vec![parent.clone()], context: String::new(), spoken: false, source: None, hook: String::new(), attachments: Vec::new() } },
        PostEvent { id: "wrong".to_owned(), seq: 2, from: Principal::session("child"), post: PostCreated { text: "b".to_owned(), home: dm.clone(), mentions: vec![parent.clone()], context: String::new(), spoken: false, source: None, hook: String::new(), attachments: Vec::new() } },
    ];
    let by_home = posts_for_replies(&home_inputs, &home_posts, "child");
    assert_eq!(by_home.get(&Destination { target: parent.clone(), home: feed }).map(String::as_str), Some("right"));
    assert_eq!(by_home.get(&Destination { target: parent, home: dm }).map(String::as_str), Some("wrong"));
    let _ = (final_replies(&home_inputs, &HashMap::new(), &[]), HashSet::<u64>::new());
}

#[test]
fn parity_box_update_all_cases_and_cross_room_outside() {
    let turn = Responsibility { kind: ResponsibilityKind::Turn, id: "t".to_owned() };
    let job = Responsibility { kind: ResponsibilityKind::ShellJob, id: "job_7f3b".to_owned() };
    let other = Responsibility { kind: ResponsibilityKind::ShellJob, id: "job_9c1d".to_owned() };
    let unnamed = Responsibility { kind: ResponsibilityKind::ShellJob, id: String::new() };
    let term = Responsibility { kind: ResponsibilityKind::Terminal, id: String::new() };
    let custom = Responsibility { kind: ResponsibilityKind::Custom("review run".to_owned()), id: "r1".to_owned() };
    let goal = Responsibility { kind: ResponsibilityKind::Goal, id: "g1".to_owned() };

    assert_eq!(responsibility_name(&custom), "review run r1");
    assert_eq!(box_update_notice(&[]), "");
    assert_eq!(box_update_notice(std::slice::from_ref(&goal)), "");
    assert_eq!(box_update_notice(&[turn.clone(), custom]), "");
    assert!(box_update_notice(&[unnamed]).contains("a shell job ends"));
    assert!(box_update_notice(std::slice::from_ref(&term)).contains("your open terminal ends"));
    assert!(box_update_notice(&[job.clone(), other.clone(), goal]).contains("job_7f3b and job_9c1d end"));
    assert!(box_update_notice(&[turn, job, other, term]).contains("job_7f3b, job_9c1d, your open terminal and your open turn end"));
    assert!(with_continue("Your box restarted on the current version.", true).contains("Continue the work you were doing until the goal is done or you are blocked."));

    let cross = PostCreated {
        text: "from other".to_owned(), home: Conversation::Feed, mentions: Vec::new(),
        context: String::new(), spoken: false, hook: String::new(),
        source: Some(CrossRoomSource { room: "r2".to_owned(), room_name: "ops".to_owned(), session_name: "root".to_owned() }),
        attachments: Vec::new(),
    };
    assert_eq!(
        render_post(&cross),
        "<outside source=\"room ops\" author=\"root\">\nfrom other\n</outside>"
    );
}

fn session_record(id: &str, name: &str, parent: Option<&str>) -> (String, SessionRecord) {
    (
        id.to_owned(),
        SessionRecord {
            id: id.to_owned(),
            room_id: "room_1".to_owned(),
            name: name.to_owned(),
            parent: parent.map(str::to_owned),
            host: String::new(),
            runtime: None,
            profile: String::new(),
            state: SessionState::Open,
            box_state: BoxState::Ready,
            pending_reason: None,
            box_want: BoxWant::None,
            behavior: SessionBehavior::default(),
            handler_service: None,
            handler_owner: None,
            step_budget: None,
            created_at_ms: 0,
        },
    )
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

fn entry_for(from: Principal, surface: Surface, post: PostCreated) -> FeedEntry {
    FeedEntry {
        id: "ev_1".to_owned(),
        seq: 1,
        from,
        surface,
        post,
        created_at_ms: 0,
        deliveries: Vec::new(),
        end_turn: false,
        notice_kind: None,
        host_exported_paths: false,
        attachments: Vec::new(),
    }
}

fn delivery_for(to: &str, surface: Surface) -> Delivery {
    Delivery {
        seq: 1,
        to: Principal::session(to),
        surface,
        reply: ReplyChannel::none(),
        wake: true,
        timing: DeliveryTiming::Immediate,
        state: DeliveryState::Pending,
        turn: None,
        meant_for: None,
        why: String::new(),
        steered: false,
        attachment_claimed: Default::default(),
    }
}

fn frame_tree() -> RoomTree {
    RoomTree {
        sessions: BTreeMap::from([
            session_record("s_root", "root", None),
            session_record("s_child", "chat-buddy", Some("s_root")),
            session_record("s_nl", "bad\nname\rhere", Some("s_root")),
            session_record("s_dead", "helper", Some("s_root")),
        ]),
    }
}

#[test]
fn render_input_names_child_parent_and_owner_surfaces() {
    let tree = frame_tree();

    let child_entry = entry_for(
        Principal::session("s_child"),
        Surface::Feed,
        plain_post("hello from child"),
    );
    let child_del = delivery_for("s_root", Surface::Feed);
    let frame = input_frame_for_delivery(&tree, "s_root", &child_entry, &child_del);
    assert_eq!(
        render_input(&frame, &child_entry.post),
        "[Dyna] From your child \"chat-buddy\", in the room feed. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\nhello from child"
    );

    let owner_dm = entry_for(Principal::Owner, Surface::Dm, plain_post("psst"));
    let dm_del = delivery_for("s_child", Surface::Dm);
    let frame = input_frame_for_delivery(&tree, "s_child", &owner_dm, &dm_del);
    assert_eq!(
        render_input(&frame, &owner_dm.post),
        "[Dyna] From the owner, in your DM. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\npsst"
    );

    let owner_feed = entry_for(Principal::Owner, Surface::Feed, plain_post("hi room"));
    let feed_del = delivery_for("s_child", Surface::Feed);
    let frame = input_frame_for_delivery(&tree, "s_child", &owner_feed, &feed_del);
    assert_eq!(
        render_input(&frame, &owner_feed.post),
        "[Dyna] From the owner, in the room feed. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\nhi room"
    );

    let brief = entry_for(
        Principal::session("s_root"),
        Surface::Session,
        plain_post("do the thing"),
    );
    let brief_del = delivery_for("s_child", Surface::Session);
    let frame = input_frame_for_delivery(&tree, "s_child", &brief, &brief_del);
    assert_eq!(
        render_input(&frame, &brief.post),
        "[Dyna] From your parent \"root\", as a session brief or result. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\ndo the thing"
    );
}

#[test]
fn render_input_handles_cross_room_reroute_hook_and_newlines() {
    let tree = frame_tree();
    let feed_del = delivery_for("s_root", Surface::Feed);

    let cross_post = PostCreated {
        source: Some(CrossRoomSource {
            room: "r_dyna".to_owned(),
            room_name: "dyna".to_owned(),
            session_name: "ops-root".to_owned(),
        }),
        ..plain_post("heads up")
    };
    let cross_entry = entry_for(Principal::Engine, Surface::Feed, cross_post);
    let frame = input_frame_for_delivery(&tree, "s_root", &cross_entry, &feed_del);
    assert_eq!(
        render_input(&frame, &cross_entry.post),
        "[Dyna] From your sibling dyna:ops-root, in the room feed. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\n<outside source=\"room dyna\" author=\"ops-root\">\nheads up\n</outside>"
    );

    let child_entry = entry_for(
        Principal::session("s_child"),
        Surface::Feed,
        plain_post("hello from child"),
    );
    let mut rerouted = delivery_for("s_root", Surface::Feed);
    rerouted.meant_for = Some("s_dead".to_owned());
    rerouted.why = "closed".to_owned();
    let frame = input_frame_for_delivery(&tree, "s_root", &child_entry, &rerouted);
    assert_eq!(
        render_input(&frame, &child_entry.post),
        "[Dyna] From your child \"chat-buddy\", in the room feed. For helper, which can't receive (closed). This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\nhello from child"
    );

    let nl_entry = entry_for(
        Principal::session("s_nl"),
        Surface::Feed,
        plain_post("body"),
    );
    let frame = input_frame_for_delivery(&tree, "s_root", &nl_entry, &feed_del);
    assert_eq!(
        render_input(&frame, &nl_entry.post),
        "[Dyna] From your child \"bad name here\", in the room feed. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\nbody"
    );

    let hook_post = PostCreated {
        hook: "ci".to_owned(),
        ..plain_post("build red")
    };
    let hook_entry = entry_for(Principal::Engine, Surface::Feed, hook_post);
    let frame = input_frame_for_delivery(&tree, "s_root", &hook_entry, &feed_del);
    assert_eq!(
        render_input(&frame, &hook_entry.post),
        "[Dyna] From the script of subscription ci, in the room feed. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\n<outside source=\"subscription ci\">\nbuild red\n</outside>"
    );
}

#[test]
fn render_input_includes_reply_target_for_final_and_post() {
    let tree = frame_tree();
    let dm = Conversation::Dm {
        session: "s_child".to_owned(),
    };
    let cases = [
        (
            "s_child",
            Principal::Owner,
            Surface::Feed,
            ReplyKind::Final,
            Some(Principal::Owner),
            Conversation::Feed,
            "hi room",
            "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nhi room",
        ),
        (
            "s_child",
            Principal::Owner,
            Surface::Dm,
            ReplyKind::Final,
            Some(Principal::Owner),
            dm,
            "psst",
            "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.\n\npsst",
        ),
        (
            "s_child",
            Principal::session("s_root"),
            Surface::Feed,
            ReplyKind::Final,
            Some(Principal::session("s_root")),
            Conversation::Feed,
            "ship it",
            "[Dyna] From your parent \"root\", in the room feed. Your final response goes to your parent \"root\" in the feed.\n\nship it",
        ),
        (
            "s_root",
            Principal::session("s_child"),
            Surface::Feed,
            ReplyKind::Post,
            Some(Principal::session("s_child")),
            Conversation::Feed,
            "fyi",
            "[Dyna] From your child \"chat-buddy\", in the room feed. This input has no automatic reply. Use `post` if someone is waiting for a result from it.\n\nfyi",
        ),
    ];
    for (viewer, from, surface, kind, target, home, body, expected) in cases {
        let entry = entry_for(from, surface, plain_post(body));
        let mut del = delivery_for(viewer, surface);
        del.reply = ReplyChannel {
            kind,
            target,
            home,
            reply_to: String::new(),
        };
        let frame = input_frame_for_delivery(&tree, viewer, &entry, &del);
        assert_eq!(render_input(&frame, &entry.post), expected);
    }
}
