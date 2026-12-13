use std::collections::{HashMap, HashSet};

use crate::address::{AddressKind, parse_address};
use crate::batch::{INPUT_BATCH_WINDOW_MS, batch_deadline_ms};
use crate::deliver::{
    DeliveryInput, Destination, Recipient, final_replies, posts_for_replies,
};
use crate::render::{
    box_update_notice, render_post, render_session_started, with_continue, wrap_outside,
};
use crate::route::{Endpoint, cant_receive, drop_undelivered, receiver, route_post};
use crate::settle::{
    NoticeKind, PendingChildWork, SettleInput, mark_superseded_notices, settle_turn,
};
use crate::tree::{Node, Tree, TreeError};
use crate::types::{
    BoxState, BoxWant, Conversation, Delivery, DeliveryState, DeliveryTiming, PendingReason,
    PostCreated, PostEvent, Principal, ReplyChannel, ReplyKind, Responsibility, ResponsibilityKind,
    SessionState, SessionWaiting, Surface, TurnCause, TurnOutcome, WaitKind,
};
use crate::waiting::{HandlerRunState, WaitFact, session_waits};

fn node(id: &str, parent: Option<&str>) -> Node {
    Node {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        host: String::new(),
    }
}

fn sample_tree() -> Tree {
    Tree::new([
        node("root", None),
        node("a", Some("root")),
        node("b", Some("a")),
        node("c", Some("root")),
    ])
}

fn mk_delivery(seq: u64, to: &str, reply: ReplyChannel) -> Delivery {
    Delivery {
        seq,
        to: Principal::session(to),
        surface: Surface::Feed,
        reply,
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

fn mk_ep(
    id: &str,
    parent: Option<&str>,
    box_state: BoxState,
    parent_only_messaging: bool,
) -> Endpoint {
    Endpoint {
        id: id.to_owned(),
        name: id.to_owned(),
        parent: parent.map(str::to_owned),
        state: SessionState::Open,
        box_state,
        pending_reason: None,
        box_want: BoxWant::None,
        parent_only_messaging,
    }
}

#[test]
fn tree_parent_for() {
    assert_eq!(
        Tree::new(Vec::new()).parent_for(&Principal::Owner, None),
        Err(TreeError::NoRoot)
    );
    let tree = sample_tree();
    let owner = Principal::Owner;
    let a = Principal::session("a");
    let cases = [
        (&owner, None, Ok("root")),
        (&owner, Some("a"), Ok("a")),
        (&a, None, Ok("a")),
        (&a, Some("a"), Ok("a")),
        (&a, Some("b"), Ok("b")),
        (&a, Some("c"), Err(TreeError::ParentOutOfScope)),
        (&a, Some("root"), Err(TreeError::ParentOutOfScope)),
        (&a, Some("missing"), Err(TreeError::ParentOutOfScope)),
        (&owner, Some("missing"), Err(TreeError::ParentNotFound)),
    ];
    for (caller, req, want) in cases {
        let got = tree.parent_for(caller, req);
        assert_eq!(got, want.map(str::to_owned));
    }
}

#[test]
fn tree_ancestry_manage_and_goals() {
    let tree = sample_tree();
    let owner = Principal::Owner;
    let a = Principal::session("a");
    assert!(tree.above("root", "b") && tree.above("a", "b"));
    assert!(!tree.above("a", "a") && !tree.above("a", "c") && !tree.above("root", "missing"));
    assert_eq!((tree.depth("root"), tree.depth("a"), tree.depth("b")), (1, 2, 3));
    assert!(tree.can_manage(&owner, "root") && !tree.can_manage(&owner, "missing"));
    assert!(tree.can_manage(&a, "b") && !tree.can_manage(&a, "c"));
    assert!(!tree.holds_goals("root") && tree.holds_goals("a") && !tree.holds_goals("missing"));
    assert!(tree.can_tend(&owner, Some("a")) && tree.can_tend(&Principal::session("root"), None));
    assert!(!tree.can_tend(&a, None) && tree.can_tend(&a, Some("b")) && !tree.can_tend(&a, Some("c")));
}

#[test]
fn tree_close_order_and_check_move() {
    let tree = Tree::new([
        node("root", None),
        node("a", Some("root")),
        node("b", Some("a")),
        node("c", Some("b")),
        node("peer", Some("root")),
        node("remote", Some("root")),
    ]);
    assert_eq!(
        tree.close_order("a"),
        Ok(vec!["c".to_owned(), "b".to_owned(), "a".to_owned()])
    );
    assert_eq!(tree.close_order("b"), Ok(vec!["c".to_owned(), "b".to_owned()]));
    assert_eq!(tree.close_order("root"), Err(TreeError::RootCannotClose));
    assert_eq!(tree.close_order("missing"), Err(TreeError::SessionNotFound));
    assert_eq!(tree.check_move("b", "peer"), Ok(()));
    assert_eq!(tree.check_move("a", "remote"), Ok(()));
    assert_eq!(tree.check_move("a", "c"), Err(TreeError::MoveCycle));
    assert_eq!(tree.check_move("a", "a"), Err(TreeError::MoveCycle));
    assert_eq!(tree.check_move("a", "outside"), Err(TreeError::ParentNotFound));
    assert_eq!(tree.check_move("root", "peer"), Err(TreeError::RootOrUnknownCannotMove));
}

#[test]
fn address_parse_and_resolve() {
    let tree = Tree::new([
        node("root", None),
        node("a", Some("root")),
        node("b", Some("a")),
        node("c", Some("a")),
    ]);
    let names = HashMap::from([("bob".to_owned(), "b".to_owned())]);
    let bob = parse_address("@bob").unwrap();
    assert_eq!(bob.kind, AddressKind::Name);
    assert_eq!(tree.resolve("b", &bob, &names), (vec!["b".to_owned()], false));
    let cross = parse_address("@other:bob").unwrap();
    assert_eq!(cross.room.as_deref(), Some("other"));
    assert_eq!(tree.resolve("b", &parse_address("@parent").unwrap(), &names), (vec!["a".to_owned()], false));
    assert_eq!(tree.resolve("b", &parse_address("@children").unwrap(), &names), (Vec::new(), true));
    assert_eq!(tree.resolve("missing", &parse_address("@children").unwrap(), &names), (Vec::new(), true));
    assert_eq!(tree.resolve("b", &parse_address("@siblings").unwrap(), &names), (vec!["c".to_owned()], true));
    assert_eq!(tree.resolve("b", &parse_address("@root").unwrap(), &names), (vec!["root".to_owned()], false));
    assert!(parse_address("@").is_err() && parse_address("@a:").is_err());
    assert!(parse_address("bob").is_err() && parse_address("@a:b:c").is_err());
}

#[test]
fn deliveries_reply_channels() {
    let tree = Tree::new([
        node("root", None),
        node("parent", Some("root")),
        node("child", Some("parent")),
    ]);
    let feed = Conversation::Feed;
    let owner_feed = tree.deliveries(&DeliveryInput {
        event_id: "ev1".to_owned(),
        seq: 1,
        from: Principal::Owner,
        surface: Surface::Feed,
        recipients: vec![Recipient { session: "child".to_owned(), explicit: true }],
        has_mentions: true,
        home: feed.clone(),
        reply_to: String::new(),
        immediate_override: false,
    });
    assert_eq!(owner_feed[0].reply.kind, ReplyKind::Final);
    assert_eq!(owner_feed[0].reply.reply_to, "ev1");

    let unmentioned = tree.deliveries(&DeliveryInput {
        event_id: "ev2".to_owned(),
        seq: 2,
        from: Principal::Owner,
        surface: Surface::Feed,
        recipients: Vec::new(),
        has_mentions: false,
        home: feed.clone(),
        reply_to: String::new(),
        immediate_override: false,
    });
    assert_eq!(unmentioned[0].to, Principal::session("root"));

    let child_result = tree.deliveries(&DeliveryInput {
        event_id: "ev4".to_owned(),
        seq: 4,
        from: Principal::session("child"),
        surface: Surface::Session,
        recipients: vec![Recipient { session: "parent".to_owned(), explicit: true }],
        has_mentions: true,
        home: feed,
        reply_to: String::new(),
        immediate_override: false,
    });
    assert_eq!(child_result[0].reply.kind, ReplyKind::Post);
}

#[test]
fn deliveries_group_and_self_filtering() {
    let tree = Tree::new([node("root", None), node("child", Some("root"))]);
    let group = tree.deliveries(&DeliveryInput {
        event_id: "ev5".to_owned(),
        seq: 5,
        from: Principal::session("root"),
        surface: Surface::Feed,
        recipients: vec![Recipient { session: "child".to_owned(), explicit: false }],
        has_mentions: true,
        home: Conversation::Feed,
        reply_to: String::new(),
        immediate_override: false,
    });
    assert_eq!(group[0].reply.kind, ReplyKind::None);

    let self_mention = tree.deliveries(&DeliveryInput {
        event_id: "ev6".to_owned(),
        seq: 6,
        from: Principal::session("child"),
        surface: Surface::Feed,
        recipients: vec![Recipient { session: "child".to_owned(), explicit: true }],
        has_mentions: true,
        home: Conversation::Feed,
        reply_to: String::new(),
        immediate_override: false,
    });
    assert!(self_mention.is_empty());
}

#[test]
fn posts_for_replies_and_final_replies() {
    let owner = Principal::Owner;
    let parent = Principal::session("parent");
    let feed = Conversation::Feed;
    let dm = Conversation::Dm { session: "child".to_owned() };
    let inputs = vec![
        mk_delivery(1, "child", ReplyChannel { kind: ReplyKind::Final, target: Some(owner.clone()), home: feed.clone(), reply_to: String::new() }),
        mk_delivery(2, "child", ReplyChannel { kind: ReplyKind::Final, target: Some(owner.clone()), home: dm.clone(), reply_to: String::new() }),
        mk_delivery(3, "child", ReplyChannel { kind: ReplyKind::Final, target: Some(parent.clone()), home: feed.clone(), reply_to: String::new() }),
        mk_delivery(4, "child", ReplyChannel { kind: ReplyKind::Post, target: Some(parent.clone()), home: feed.clone(), reply_to: String::new() }),
    ];
    let events = vec![
        PostEvent {
            id: "to-parent".to_owned(),
            seq: 2,
            from: Principal::session("child"),
            post: PostCreated { text: "done".to_owned(), home: feed.clone(), mentions: vec![parent.clone()], context: String::new(), spoken: false, source: None, hook: String::new(), attachments: Vec::new() },
        },
        PostEvent {
            id: "to-owner".to_owned(),
            seq: 3,
            from: Principal::session("child"),
            post: PostCreated { text: "summary".to_owned(), home: feed.clone(), mentions: Vec::new(), context: String::new(), spoken: false, source: None, hook: String::new(), attachments: Vec::new() },
        },
    ];
    let matched = posts_for_replies(&inputs, &events, "child");
    assert_eq!(matched.get(&Destination { target: owner.clone(), home: feed.clone() }), Some(&"to-owner".to_owned()));
    assert_eq!(matched.get(&Destination { target: parent, home: feed.clone() }), Some(&"to-parent".to_owned()));
    assert!(!matched.contains_key(&Destination { target: owner.clone(), home: dm.clone() }));

    let ended = vec!["end1".to_owned(), "end2".to_owned()];
    let posts_with_end = HashMap::from([
        (Destination { target: owner.clone(), home: feed }, "earlier".to_owned()),
        (Destination { target: owner, home: dm }, "end1".to_owned()),
    ]);
    let finals = final_replies(&inputs, &posts_with_end, &ended);
    assert_eq!(finals.len(), 3);
    assert_eq!((finals[0].posted.as_str(), finals[1].posted.as_str(), finals[2].posted.as_str()), ("end2", "end1", "end2"));
}

#[test]
fn route_escalation_refusal_and_atomicity() {
    let tree = Tree::new([
        node("root", None),
        node("lead", Some("root")),
        node("worker", Some("lead")),
        node("wf", Some("lead")),
        node("other", Some("root")),
    ]);
    let endpoints = HashMap::from([
        ("root".to_owned(), mk_ep("root", None, BoxState::Ready, false)),
        ("lead".to_owned(), mk_ep("lead", Some("root"), BoxState::Failed, false)),
        ("worker".to_owned(), mk_ep("worker", Some("lead"), BoxState::Ready, false)),
        ("wf".to_owned(), mk_ep("wf", Some("lead"), BoxState::Ready, true)),
        ("other".to_owned(), mk_ep("other", Some("root"), BoxState::Ready, false)),
    ]);
    assert_eq!(cant_receive(&endpoints["lead"]), "box failed");
    let escalated = receiver(&tree, &endpoints, &Principal::session("worker"), "lead").unwrap();
    assert_eq!((escalated.to.as_str(), escalated.why.as_str()), ("root", "box failed"));
    assert!(receiver(&tree, &endpoints, &Principal::session("worker"), "other").is_err());
    let restricted_err = receiver(&tree, &endpoints, &Principal::session("wf"), "worker").unwrap_err();
    assert!(restricted_err.0.contains("this session can message only its parent (lead)."));

    let mut batch = vec![
        mk_delivery(1, "lead", ReplyChannel::none()),
        mk_delivery(2, "other", ReplyChannel::none()),
    ];
    assert!(route_post(&tree, &endpoints, &Principal::session("worker"), &mut batch).is_err());
    assert_eq!(batch[0].to, Principal::session("lead"));
    assert!(batch[0].meant_for.is_none());

    let open_only = Tree::new([node("root", None), node("worker", Some("lead"))]);
    let mut closed_eps = endpoints.clone();
    closed_eps.get_mut("lead").unwrap().state = SessionState::Closed;
    let closed_esc = receiver(&open_only, &closed_eps, &Principal::session("worker"), "lead").unwrap();
    assert_eq!((closed_esc.to.as_str(), closed_esc.why.as_str()), ("root", "closed"));
}

#[test]
fn route_pending_reason_and_drop_undelivered() {
    let tree = Tree::new([node("root", None), node("lead", Some("root")), node("worker", Some("lead"))]);
    let mut endpoints = HashMap::from([
        ("root".to_owned(), mk_ep("root", None, BoxState::Ready, false)),
        ("lead".to_owned(), mk_ep("lead", Some("root"), BoxState::Pending, false)),
        ("worker".to_owned(), mk_ep("worker", Some("lead"), BoxState::Ready, false)),
    ]);
    endpoints.get_mut("lead").unwrap().pending_reason = Some(PendingReason::RoomHost);
    assert_eq!(cant_receive(&endpoints["lead"]), "box can't be placed");
    endpoints.get_mut("lead").unwrap().pending_reason = Some(PendingReason::Capacity);
    assert_eq!(cant_receive(&endpoints["lead"]), "");

    let mut inbox = vec![mk_delivery(20, "worker", ReplyChannel::none())];
    let dropped = drop_undelivered(&tree, &endpoints, "worker", &mut inbox, &HashSet::new());
    assert_eq!(dropped.dropped_count, 1);
    assert!(inbox.is_empty());
    let notice = dropped.notify.unwrap();
    assert_eq!(notice.to, "lead");
    assert!(notice.text.contains("1 undelivered message"));
}

#[test]
fn waiting_propagates_active_turns_and_labels() {
    let facts = vec![
        WaitFact { id: "root".to_owned(), parent: None, name: "root".to_owned(), jobs: 0, owner_pending: 0, turn_running: false, handler: HandlerRunState::None },
        WaitFact { id: "lead".to_owned(), parent: Some("root".to_owned()), name: "lead".to_owned(), jobs: 1, owner_pending: 0, turn_running: false, handler: HandlerRunState::None },
        WaitFact { id: "worker".to_owned(), parent: Some("lead".to_owned()), name: "worker".to_owned(), jobs: 0, owner_pending: 0, turn_running: true, handler: HandlerRunState::None },
    ];
    let waits = session_waits(&facts);
    assert_eq!(waits.get("lead"), Some(&SessionWaiting { kind: WaitKind::Jobs, count: 1, name: String::new() }));
    assert_eq!(waits.get("root"), Some(&SessionWaiting { kind: WaitKind::Children, count: 1, name: "lead".to_owned() }));
    assert!(!waits.contains_key("worker"));
    assert_eq!(SessionWaiting { kind: WaitKind::Owner, count: 2, name: String::new() }.label(), "the owner");
    assert_eq!(SessionWaiting { kind: WaitKind::Jobs, count: 1, name: String::new() }.label(), "1 job");
    assert_eq!(SessionWaiting { kind: WaitKind::Jobs, count: 3, name: String::new() }.label(), "3 jobs");
    assert_eq!(SessionWaiting { kind: WaitKind::Children, count: 1, name: "sub".to_owned() }.label(), "child sub");
    assert_eq!(SessionWaiting { kind: WaitKind::Children, count: 2, name: String::new() }.label(), "2 children");
    assert_eq!(SessionWaiting { kind: WaitKind::Handler, count: 1, name: "ci".to_owned() }.label(), "handler ci");
    assert_eq!(SessionWaiting { kind: WaitKind::Handler, count: 0, name: "ci".to_owned() }.label(), "0 handlers");
}

#[test]
fn settle_turn_consumes_taken_inputs_and_carries_waiting_replies() {
    let parent_reply = ReplyChannel { kind: ReplyKind::Final, target: Some(Principal::session("lead")), home: Conversation::Feed, reply_to: String::new() };
    let mut d1 = mk_delivery(1, "worker", parent_reply.clone());
    d1.state = DeliveryState::Taken;
    d1.turn = Some("t1".to_owned());
    let mut d2 = mk_delivery(2, "worker", ReplyChannel::none());
    d2.state = DeliveryState::Taken;
    d2.turn = Some("t1".to_owned());
    let mut deliveries = vec![d1, d2];

    let out = settle_turn(&mut deliveries, &SettleInput {
        session: "worker".to_owned(), session_name: "worker".to_owned(), turn_id: "t1".to_owned(),
        outcome: TurnOutcome::Completed, cause: TurnCause::None, final_text: "launched".to_owned(),
        deferred_retry: false, no_reply_posts: false, shell_jobs: 0,
        turn_posts: Vec::new(), ended_posts: Vec::new(), current_wait: None,
        child_at_work: Some(PendingChildWork { count: 1, min_name: "sub".to_owned() }),
        previous_owed: Vec::new(),
    });
    assert_eq!((deliveries[0].state, deliveries[1].state, deliveries[1].wake), (DeliveryState::Read, DeliveryState::Read, true));
    assert_eq!(out.waiting_notice.as_deref(), Some("worker's turn ended; it is waiting for child sub."));
    assert_eq!(out.next_owed, vec![parent_reply.clone()]);

    let out2 = settle_turn(&mut deliveries, &SettleInput {
        session: "worker".to_owned(), session_name: "worker".to_owned(), turn_id: "t2".to_owned(),
        outcome: TurnOutcome::Completed, cause: TurnCause::None, final_text: "done".to_owned(),
        deferred_retry: false, no_reply_posts: false, shell_jobs: 0,
        turn_posts: Vec::new(), ended_posts: Vec::new(), current_wait: None,
        child_at_work: None, previous_owed: out.next_owed,
    });
    assert!(out2.next_owed.is_empty() && out2.replies.len() == 1 && out2.replies[0].reply == parent_reply);
}

#[test]
fn settle_turn_failed_inputs_are_consumed_even_if_never_sent() {
    for cause in [TurnCause::None, TurnCause::InputUnsent, TurnCause::NotStarted] {
        let mut claimed = mk_delivery(1, "worker", ReplyChannel::none());
        claimed.state = DeliveryState::Taken;
        claimed.turn = Some("t1".to_owned());
        claimed.steered = true;
        let mut deliveries = vec![claimed, mk_delivery(2, "worker", ReplyChannel::none())];
        settle_turn(&mut deliveries, &SettleInput {
            session: "worker".to_owned(), session_name: "worker".to_owned(), turn_id: "t1".to_owned(),
            outcome: TurnOutcome::Failed, cause, final_text: String::new(),
            deferred_retry: false, no_reply_posts: false, shell_jobs: 0,
            turn_posts: Vec::new(), ended_posts: Vec::new(), current_wait: None,
            child_at_work: None, previous_owed: Vec::new(),
        });
        assert_eq!(deliveries[0].state, DeliveryState::Read);
        assert_eq!(deliveries[0].turn.as_deref(), Some("t1"));
        assert_eq!(deliveries[1].state, DeliveryState::Pending);
        assert!(deliveries[1].wake);
    }
}

#[test]
fn settle_turn_superseded_notices() {
    let mut notices = vec![
        mk_delivery(10, "root", ReplyChannel::none()),
        mk_delivery(11, "root", ReplyChannel::none()),
        mk_delivery(12, "root", ReplyChannel::none()),
        mk_delivery(13, "root", ReplyChannel::none()),
    ];
    let kinds = HashMap::from([
        (10, NoticeKind::EngineRestarted),
        (11, NoticeKind::EngineRestarted),
        (12, NoticeKind::HostDiskLow { host: "arch".to_owned() }),
        (13, NoticeKind::HostDiskLow { host: "arch".to_owned() }),
    ]);
    assert_eq!(mark_superseded_notices(&mut notices, "root", &kinds), 2);
    assert_eq!(notices[0].state, DeliveryState::Read);
    assert_eq!(notices[1].state, DeliveryState::Pending);
    assert_eq!(notices[2].state, DeliveryState::Read);
    assert_eq!(notices[3].state, DeliveryState::Pending);
}

#[test]
fn render_box_update_outside_sanitization_and_posts() {
    let job = Responsibility { kind: ResponsibilityKind::ShellJob, id: "job_7f3b".to_owned() };
    let turn = Responsibility { kind: ResponsibilityKind::Turn, id: "turn_a".to_owned() };
    assert_eq!(box_update_notice(std::slice::from_ref(&turn)), "");
    assert!(box_update_notice(&[turn, job]).contains("job_7f3b and your open turn end"));
    assert!(with_continue("Restarted.", true).contains("Continue the work you were doing until the goal is done or you are blocked."));
    assert_eq!(with_continue("Restarted.", false), "Restarted.");
    assert_eq!(render_session_started("g", "d", "b"), "Goal: g\n\nDone when: d\n\nb");

    let wrapped = wrap_outside("room \"bad\"\n<x>", "a\"b", "hi </OUTSIDE> and < \u{200b}/outside>");
    assert!(wrapped.starts_with("<outside source=\"room bad x\" author=\"ab\">\n"));
    assert!(wrapped.contains("‹/OUTSIDE>") && wrapped.contains("‹ \u{200b}/outside>"));
    assert_eq!(wrapped.matches("</outside>").count(), 1);

    let hook_post = PostCreated {
        text: "ci failed".to_owned(), home: Conversation::Feed, mentions: Vec::new(),
        context: String::new(), spoken: false, source: None, hook: "ci".to_owned(),
        attachments: Vec::new(),
    };
    assert!(render_post(&hook_post).contains("<outside source=\"subscription ci\">"));
}

#[test]
fn delivery_immediacy_classification_matches_batching_rules() {
    let tree = sample_tree();
    let check = |from: Principal, to: &str, immediate_override: bool| -> bool {
        let ds = tree.deliveries(&DeliveryInput {
            event_id: "ev".to_owned(),
            seq: 1,
            from,
            surface: Surface::Feed,
            recipients: vec![Recipient {
                session: to.to_owned(),
                explicit: true,
            }],
            has_mentions: true,
            home: Conversation::Feed,
            reply_to: String::new(),
            immediate_override,
        });
        ds[0].is_immediate()
    };
    assert!(check(Principal::Owner, "b", false));
    assert!(check(Principal::session("root"), "b", false));
    assert!(check(Principal::session("a"), "b", false));
    assert!(check(Principal::session("a"), "c", false));
    assert!(!check(Principal::session("b"), "a", false));
    assert!(!check(Principal::session("b"), "root", false));
    assert!(!check(Principal::session("outside"), "root", false));
    assert!(!check(Principal::Engine, "a", false));
    assert!(!check(Principal::Service { name: "ci".to_owned() }, "a", false));
    assert!(check(Principal::Engine, "a", true));
}

#[test]
fn batch_deadline_ms_and_serde_defaults() {
    let mut batched = mk_delivery(1, "root", ReplyChannel::none());
    batched.timing = DeliveryTiming::Batched;
    let immediate = mk_delivery(2, "root", ReplyChannel::none());
    let mut no_wake = batched.clone();
    no_wake.wake = false;

    assert_eq!(batch_deadline_ms(0, 0, 10_000, std::slice::from_ref(&batched)), None);
    assert_eq!(batch_deadline_ms(10_000, 0, 10_000 + INPUT_BATCH_WINDOW_MS, std::slice::from_ref(&batched)), None);
    assert_eq!(batch_deadline_ms(10_000, 0, 25_000, std::slice::from_ref(&no_wake)), None);
    assert_eq!(batch_deadline_ms(10_000, 0, 25_000, std::slice::from_ref(&batched)), Some(70_000));
    assert_eq!(batch_deadline_ms(10_000, 1, 25_000, std::slice::from_ref(&batched)), None);
    assert_eq!(batch_deadline_ms(10_000, 0, 25_000, &[batched, immediate]), None);

    let legacy_delivery: Delivery = serde_json::from_str(
        r#"{"seq":1,"to":{"kind":"session","session":"s1"},"surface":"feed","reply":{"kind":"none"},"wake":true}"#,
    )
    .unwrap();
    assert!(legacy_delivery.is_immediate());
    let legacy_entry: crate::api::EntryDelivery = serde_json::from_str(
        r#"{"to":{"kind":"session","session":"s1"},"surface":"feed","reply":{"kind":"none"},"wake":true}"#,
    )
    .unwrap();
    assert!(legacy_entry.immediate);
}

#[test]
fn post_tool_spec_exposes_paths_and_session_omits_local_host() {
    let post = crate::tools::tool_specs()
        .into_iter()
        .find(|spec| spec.name == "post")
        .unwrap();
    assert!(!post.description.contains("/box/shared"));
    assert!(post.description.contains("paths"));
    let props = post.parameters["properties"].as_object().unwrap();
    for expected in [
        "text",
        "forward",
        "mentions",
        "paths",
        "reply_to",
        "end_turn",
        "client_id",
    ] {
        assert!(props.contains_key(expected), "{expected}");
    }
    let session = crate::tools::tool_specs()
        .into_iter()
        .find(|spec| spec.name == "session")
        .unwrap();
    assert!(!session.description.contains("host: local"));
}
