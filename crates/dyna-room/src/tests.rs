use std::collections::{HashMap, HashSet};

use crate::address::{AddressKind, parse_address};
use crate::checkin::{
    ActivityStatus, CHECKIN_ESCALATE_MS, CHECKIN_IDLE_MS, CHECKIN_INTERVAL_MS, FAILURE_SETTLE_MS,
    CheckinSession, FailureRecord, GoalSnapshot, ReportRecord, plan_checkins, plan_failures,
};
use crate::deliver::{
    DeliveryInput, Destination, Recipient, final_replies, posts_for_replies,
};
use crate::render::{
    box_update_notice, render_checkin, render_failures, render_post, render_session_started,
    with_continue,
};
use crate::route::{Endpoint, cant_receive, drop_undelivered, receiver, route_post};
use crate::settle::{
    NoticeKind, PendingChildWork, SettleInput, mark_superseded_notices, settle_turn,
};
use crate::tree::{Node, Tree, TreeError};
use crate::types::{
    BoxState, BoxWant, Conversation, Delivery, DeliveryState, FailureKind, PendingReason,
    PostCreated, PostEvent, Principal, ReplyChannel, ReplyKind, Responsibility,
    ResponsibilityKind, SessionState, SessionWaiting, Surface, TurnCause, TurnOutcome, TurnQueue,
    WaitKind,
};
use crate::waiting::{WaitFact, WorkflowRunState, session_waits};

fn node(id: &str, parent: Option<&str>) -> Node {
    Node {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        host: String::new(),
    }
}

#[test]
fn tree_parent_for_ancestry_manage_and_goals() {
    assert_eq!(
        Tree::new(Vec::new()).parent_for(&Principal::Owner, None),
        Err(TreeError::NoRoot)
    );
    let tree = Tree::new([
        node("root", None),
        node("a", Some("root")),
        node("b", Some("a")),
        node("c", Some("root")),
    ]);
    let owner = Principal::Owner;
    let a = Principal::session("a");

    assert_eq!(tree.parent_for(&owner, None), Ok("root".to_owned()));
    assert_eq!(tree.parent_for(&owner, Some("a")), Ok("a".to_owned()));
    assert_eq!(tree.parent_for(&a, None), Ok("a".to_owned()));
    assert_eq!(tree.parent_for(&a, Some("a")), Ok("a".to_owned()));
    assert_eq!(tree.parent_for(&a, Some("b")), Ok("b".to_owned()));
    assert_eq!(
        tree.parent_for(&a, Some("c")),
        Err(TreeError::ParentOutOfScope)
    );
    assert_eq!(
        tree.parent_for(&a, Some("root")),
        Err(TreeError::ParentOutOfScope)
    );
    assert_eq!(
        tree.parent_for(&a, Some("missing")),
        Err(TreeError::ParentOutOfScope)
    );
    assert_eq!(
        tree.parent_for(&owner, Some("missing")),
        Err(TreeError::ParentNotFound)
    );

    assert!(tree.above("root", "b"));
    assert!(tree.above("a", "b"));
    assert!(!tree.above("a", "a"));
    assert!(!tree.above("a", "c"));
    assert!(!tree.above("root", "missing"));
    assert_eq!(tree.depth("root"), 1);
    assert_eq!(tree.depth("a"), 2);
    assert_eq!(tree.depth("b"), 3);

    assert!(tree.can_manage(&owner, "root"));
    assert!(!tree.can_manage(&owner, "missing"));
    assert!(tree.can_manage(&a, "b"));
    assert!(!tree.can_manage(&a, "c"));

    assert!(!tree.holds_goals("root"));
    assert!(tree.holds_goals("a"));
    assert!(!tree.holds_goals("missing"));

    assert!(tree.can_tend(&owner, Some("a")));
    assert!(tree.can_tend(&Principal::session("root"), None));
    assert!(!tree.can_tend(&a, None));
    assert!(tree.can_tend(&a, Some("b")));
    assert!(!tree.can_tend(&a, Some("c")));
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
    assert_eq!(
        tree.close_order("b"),
        Ok(vec!["c".to_owned(), "b".to_owned()])
    );
    assert_eq!(tree.close_order("root"), Err(TreeError::RootCannotClose));
    assert_eq!(tree.close_order("missing"), Err(TreeError::SessionNotFound));

    assert_eq!(tree.check_move("b", "peer"), Ok(()));
    assert_eq!(tree.check_move("a", "remote"), Ok(()));
    assert_eq!(tree.check_move("a", "c"), Err(TreeError::MoveCycle));
    assert_eq!(tree.check_move("a", "a"), Err(TreeError::MoveCycle));
    assert_eq!(
        tree.check_move("a", "outside"),
        Err(TreeError::ParentNotFound)
    );
    assert_eq!(
        tree.check_move("root", "peer"),
        Err(TreeError::RootOrUnknownCannotMove)
    );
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
    assert_eq!(
        tree.resolve("b", &cross, &names),
        (vec!["b".to_owned()], false)
    );

    let parent = parse_address("@parent").unwrap();
    assert_eq!(
        tree.resolve("b", &parent, &names),
        (vec!["a".to_owned()], false)
    );

    let children = parse_address("@children").unwrap();
    assert_eq!(tree.resolve("b", &children, &names), (Vec::new(), true));

    let siblings = parse_address("@siblings").unwrap();
    assert_eq!(
        tree.resolve("b", &siblings, &names),
        (vec!["c".to_owned()], true)
    );

    let root = parse_address("@root").unwrap();
    assert_eq!(
        tree.resolve("b", &root, &names),
        (vec!["root".to_owned()], false)
    );

    assert!(parse_address("@").is_err());
    assert!(parse_address("@a:").is_err());
    assert!(parse_address("bob").is_err());
    assert!(parse_address("@a:b:c").is_err());
}

#[test]
fn deliveries_reply_channels_and_filtering() {
    let tree = Tree::new([
        node("root", None),
        node("parent", Some("root")),
        node("child", Some("parent")),
        node("sibling", Some("parent")),
    ]);
    let owner = Principal::Owner;
    let feed = Conversation::Feed;
    let dm = Conversation::Dm {
        session: "child".to_owned(),
    };

    let owner_feed = tree.deliveries(&DeliveryInput {
        event_id: "ev1".to_owned(),
        seq: 1,
        from: owner.clone(),
        surface: Surface::Feed,
        recipients: vec![Recipient {
            session: "child".to_owned(),
            explicit: true,
        }],
        has_mentions: true,
        home: feed.clone(),
        reply_to: String::new(),
    });
    assert_eq!(owner_feed.len(), 1);
    assert_eq!(owner_feed[0].reply.kind, ReplyKind::Final);
    assert_eq!(owner_feed[0].reply.reply_to, "ev1");

    let owner_unmentioned = tree.deliveries(&DeliveryInput {
        event_id: "ev2".to_owned(),
        seq: 2,
        from: owner.clone(),
        surface: Surface::Feed,
        recipients: Vec::new(),
        has_mentions: false,
        home: feed.clone(),
        reply_to: String::new(),
    });
    assert_eq!(owner_unmentioned.len(), 1);
    assert_eq!(owner_unmentioned[0].to, Principal::session("root"));

    let parent_post = tree.deliveries(&DeliveryInput {
        event_id: "ev3".to_owned(),
        seq: 3,
        from: Principal::session("parent"),
        surface: Surface::Feed,
        recipients: vec![Recipient {
            session: "child".to_owned(),
            explicit: true,
        }],
        has_mentions: true,
        home: feed.clone(),
        reply_to: String::new(),
    });
    assert_eq!(parent_post[0].reply.kind, ReplyKind::Final);

    let child_result = tree.deliveries(&DeliveryInput {
        event_id: "ev4".to_owned(),
        seq: 4,
        from: Principal::session("child"),
        surface: Surface::Session,
        recipients: vec![Recipient {
            session: "parent".to_owned(),
            explicit: true,
        }],
        has_mentions: true,
        home: feed.clone(),
        reply_to: String::new(),
    });
    assert_eq!(child_result[0].reply.kind, ReplyKind::Post);

    let group = tree.deliveries(&DeliveryInput {
        event_id: "ev5".to_owned(),
        seq: 5,
        from: Principal::session("parent"),
        surface: Surface::Feed,
        recipients: vec![Recipient {
            session: "child".to_owned(),
            explicit: false,
        }],
        has_mentions: true,
        home: dm,
        reply_to: String::new(),
    });
    assert_eq!(group[0].reply.kind, ReplyKind::None);

    let self_mention = tree.deliveries(&DeliveryInput {
        event_id: "ev6".to_owned(),
        seq: 6,
        from: Principal::session("child"),
        surface: Surface::Feed,
        recipients: vec![Recipient {
            session: "child".to_owned(),
            explicit: true,
        }],
        has_mentions: true,
        home: feed,
        reply_to: String::new(),
    });
    assert!(self_mention.is_empty());
}

#[test]
fn posts_for_replies_and_final_replies_end_posts() {
    let owner = Principal::Owner;
    let parent = Principal::session("parent");
    let feed = Conversation::Feed;
    let dm = Conversation::Dm {
        session: "child".to_owned(),
    };
    let mk = |target: Principal, home: Conversation, kind: ReplyKind| Delivery {
        seq: 1,
        to: Principal::session("child"),
        surface: Surface::Feed,
        reply: ReplyChannel {
            kind,
            target: Some(target),
            home,
            reply_to: String::new(),
        },
        wake: true,
        state: DeliveryState::Read,
        turn: Some("t1".to_owned()),
        queue: None,
        meant_for: None,
        why: String::new(),
    };
    let inputs = vec![
        mk(owner.clone(), feed.clone(), ReplyKind::Final),
        mk(owner.clone(), dm.clone(), ReplyKind::Final),
        mk(parent.clone(), feed.clone(), ReplyKind::Final),
        mk(parent.clone(), feed.clone(), ReplyKind::Post),
    ];
    let events = vec![
        PostEvent {
            id: "to-parent".to_owned(),
            seq: 2,
            from: Principal::session("child"),
            post: PostCreated {
                text: "done".to_owned(),
                home: feed.clone(),
                mentions: vec![parent.clone()],
                context: String::new(),
                spoken: false,
                source: None,
                hook: String::new(),
            },
        },
        PostEvent {
            id: "to-owner".to_owned(),
            seq: 3,
            from: Principal::session("child"),
            post: PostCreated {
                text: "summary".to_owned(),
                home: feed.clone(),
                mentions: Vec::new(),
                context: String::new(),
                spoken: false,
                source: None,
                hook: String::new(),
            },
        },
    ];
    let matched = posts_for_replies(&inputs, &events, "child");
    assert_eq!(
        matched.get(&Destination {
            target: owner.clone(),
            home: feed.clone()
        }),
        Some(&"to-owner".to_owned())
    );
    assert_eq!(
        matched.get(&Destination {
            target: parent.clone(),
            home: feed.clone()
        }),
        Some(&"to-parent".to_owned())
    );
    assert!(!matched.contains_key(&Destination {
        target: owner.clone(),
        home: dm.clone()
    }));

    let ended = vec!["end1".to_owned(), "end2".to_owned()];
    let mut posts_with_end = HashMap::new();
    posts_with_end.insert(
        Destination {
            target: owner.clone(),
            home: feed,
        },
        "earlier".to_owned(),
    );
    posts_with_end.insert(
        Destination {
            target: owner,
            home: dm,
        },
        "end1".to_owned(),
    );
    let finals = final_replies(&inputs, &posts_with_end, &ended);
    assert_eq!(finals.len(), 3);
    assert_eq!(finals[0].posted, "end2");
    assert_eq!(finals[1].posted, "end1");
    assert_eq!(finals[2].posted, "end2");
}

#[test]
fn route_chain_of_command_escalation_and_drop_undelivered() {
    let tree = Tree::new([
        node("root", None),
        node("lead", Some("root")),
        node("worker", Some("lead")),
        node("other", Some("root")),
    ]);
    let ep = |id: &str, parent: Option<&str>, box_state: BoxState, is_workflow: bool| Endpoint {
        id: id.to_owned(),
        name: id.to_owned(),
        parent: parent.map(str::to_owned),
        state: SessionState::Open,
        box_state,
        pending_reason: None,
        box_want: BoxWant::None,
        is_workflow,
    };
    let mut endpoints = HashMap::from([
        ("root".to_owned(), ep("root", None, BoxState::Ready, false)),
        (
            "lead".to_owned(),
            ep("lead", Some("root"), BoxState::Failed, false),
        ),
        (
            "worker".to_owned(),
            ep("worker", Some("lead"), BoxState::Ready, false),
        ),
        (
            "other".to_owned(),
            ep("other", Some("root"), BoxState::Ready, false),
        ),
    ]);

    assert_eq!(cant_receive(&endpoints["lead"]), "box failed");
    let escalated = receiver(&tree, &endpoints, &Principal::session("worker"), "lead").unwrap();
    assert_eq!(escalated.to, "root");
    assert_eq!(escalated.why, "box failed");

    let refused = receiver(&tree, &endpoints, &Principal::session("worker"), "other");
    assert!(refused.is_err());

    let mut deliveries = vec![Delivery {
        seq: 10,
        to: Principal::session("lead"),
        surface: Surface::Feed,
        reply: ReplyChannel::none(),
        wake: true,
        state: DeliveryState::Pending,
        turn: None,
        queue: None,
        meant_for: None,
        why: String::new(),
    }];
    route_post(&tree, &endpoints, &Principal::session("worker"), &mut deliveries).unwrap();
    assert_eq!(deliveries[0].to, Principal::session("root"));
    assert_eq!(deliveries[0].meant_for.as_deref(), Some("lead"));
    assert_eq!(deliveries[0].why, "box failed");

    // Pending lasting reason cannot receive; capacity wait can.
    endpoints.get_mut("lead").unwrap().box_state = BoxState::Pending;
    endpoints.get_mut("lead").unwrap().pending_reason = Some(PendingReason::RoomHost);
    assert_eq!(cant_receive(&endpoints["lead"]), "box can't be placed");
    endpoints.get_mut("lead").unwrap().pending_reason = Some(PendingReason::Capacity);
    assert_eq!(cant_receive(&endpoints["lead"]), "");

    let mut inbox = vec![Delivery {
        seq: 20,
        to: Principal::session("worker"),
        surface: Surface::Feed,
        reply: ReplyChannel::none(),
        wake: true,
        state: DeliveryState::Pending,
        turn: None,
        queue: None,
        meant_for: None,
        why: String::new(),
    }];
    let dropped = drop_undelivered(&tree, &endpoints, "worker", &mut inbox, &HashSet::new());
    assert_eq!(dropped.dropped_count, 1);
    assert!(inbox.is_empty());
    let notice = dropped.notify.unwrap();
    assert_eq!(notice.to, "lead");
    assert!(notice.text.contains("1 undelivered message"));
}

#[test]
fn waiting_propagates_active_turns_and_prioritizes_owner_and_jobs() {
    let facts = vec![
        WaitFact {
            id: "root".to_owned(),
            parent: None,
            name: "root".to_owned(),
            jobs: 0,
            owner_pending: 0,
            turn_running: false,
            workflow: WorkflowRunState::None,
        },
        WaitFact {
            id: "lead".to_owned(),
            parent: Some("root".to_owned()),
            name: "lead".to_owned(),
            jobs: 1,
            owner_pending: 0,
            turn_running: false,
            workflow: WorkflowRunState::None,
        },
        WaitFact {
            id: "worker".to_owned(),
            parent: Some("lead".to_owned()),
            name: "worker".to_owned(),
            jobs: 0,
            owner_pending: 0,
            turn_running: true,
            workflow: WorkflowRunState::None,
        },
    ];
    let waits = session_waits(&facts);
    assert_eq!(
        waits.get("lead"),
        Some(&SessionWaiting {
            kind: WaitKind::Jobs,
            count: 1,
            name: String::new()
        })
    );
    assert_eq!(
        waits.get("root"),
        Some(&SessionWaiting {
            kind: WaitKind::Children,
            count: 1,
            name: "worker".to_owned()
        })
    );
    assert!(!waits.contains_key("worker"));
}

#[test]
fn settle_turn_handles_steer_requeue_waiting_line_replies_owed_and_superseded() {
    let parent_reply = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(Principal::session("lead")),
        home: Conversation::Feed,
        reply_to: String::new(),
    };
    let mut deliveries = vec![
        Delivery {
            seq: 1,
            to: Principal::session("worker"),
            surface: Surface::Feed,
            reply: parent_reply.clone(),
            wake: true,
            state: DeliveryState::Taken,
            turn: Some("t1".to_owned()),
            queue: None,
            meant_for: None,
            why: String::new(),
        },
        Delivery {
            seq: 2,
            to: Principal::session("worker"),
            surface: Surface::Feed,
            reply: ReplyChannel::none(),
            wake: true,
            state: DeliveryState::Taken,
            turn: Some("t1".to_owned()),
            queue: Some(TurnQueue::Steer),
            meant_for: None,
            why: String::new(),
        },
    ];

    let out = settle_turn(
        &mut deliveries,
        &SettleInput {
            session: "worker".to_owned(),
            session_name: "worker".to_owned(),
            turn_id: "t1".to_owned(),
            outcome: TurnOutcome::Completed,
            cause: TurnCause::None,
            final_text: "launched child".to_owned(),
            deferred_retry: false,
            is_workflow: false,
            shell_jobs: 0,
            unread_seqs: HashSet::new(),
            turn_posts: Vec::new(),
            ended_posts: Vec::new(),
            current_wait: None,
            child_at_work: Some(PendingChildWork {
                count: 1,
                min_name: "sub".to_owned(),
            }),
            previous_owed: Vec::new(),
        },
    );

    // Consumed input is read; unconsumed steer is requeued with wake intact.
    assert_eq!(deliveries[0].state, DeliveryState::Read);
    assert_eq!(deliveries[1].state, DeliveryState::Pending);
    assert!(deliveries[1].wake);
    assert_eq!(
        out.waiting_notice.as_deref(),
        Some("worker's turn ended; it is waiting for sub.")
    );
    assert_eq!(out.next_owed, vec![parent_reply.clone()]);

    // Subsequent non-waiting turn pays owed reply.
    let out2 = settle_turn(
        &mut deliveries,
        &SettleInput {
            session: "worker".to_owned(),
            session_name: "worker".to_owned(),
            turn_id: "t2".to_owned(),
            outcome: TurnOutcome::Completed,
            cause: TurnCause::None,
            final_text: "all done".to_owned(),
            deferred_retry: false,
            is_workflow: false,
            shell_jobs: 0,
            unread_seqs: HashSet::new(),
            turn_posts: Vec::new(),
            ended_posts: Vec::new(),
            current_wait: None,
            child_at_work: None,
            previous_owed: out.next_owed,
        },
    );
    assert!(out2.next_owed.is_empty());
    assert_eq!(out2.replies.len(), 1);
    assert_eq!(out2.replies[0].reply, parent_reply);

    // Superseded restart notices.
    let mut notices = vec![
        Delivery {
            seq: 10,
            to: Principal::session("root"),
            surface: Surface::Engine,
            reply: ReplyChannel::none(),
            wake: true,
            state: DeliveryState::Pending,
            turn: None,
            queue: None,
            meant_for: None,
            why: String::new(),
        },
        Delivery {
            seq: 11,
            to: Principal::session("root"),
            surface: Surface::Engine,
            reply: ReplyChannel::none(),
            wake: true,
            state: DeliveryState::Pending,
            turn: None,
            queue: None,
            meant_for: None,
            why: String::new(),
        },
    ];
    let kinds = HashMap::from([
        (10, NoticeKind::EngineRestarted),
        (11, NoticeKind::EngineRestarted),
    ]);
    assert_eq!(mark_superseded_notices(&mut notices, "root", &kinds), 1);
    assert_eq!(notices[0].state, DeliveryState::Read);
    assert_eq!(notices[1].state, DeliveryState::Pending);
}

#[test]
fn checkin_and_failure_settle_parity() {
    let now = 10_000_000_000i64;
    let mut sessions = vec![
        CheckinSession {
            id: "root".to_owned(),
            name: "root".to_owned(),
            box_state: BoxState::Ready,
            report: ReportRecord {
                reported_ms: now - CHECKIN_INTERVAL_MS - 1_000,
                ..ReportRecord::default()
            },
            ..CheckinSession::default()
        },
        CheckinSession {
            id: "child".to_owned(),
            parent: Some("root".to_owned()),
            name: "child".to_owned(),
            box_state: BoxState::Ready,
            box_changed_ms: now - FAILURE_SETTLE_MS + 1_000,
            activity: ActivityStatus::Idle,
            last_ms: now - CHECKIN_IDLE_MS - 1_000,
            goal: Some(GoalSnapshot {
                id: "g1".to_owned(),
                text: "finish work".to_owned(),
                open: 1,
                total: 1,
                progress_ms: now - CHECKIN_IDLE_MS - 1_000,
                silent: false,
            }),
            failure: FailureRecord {
                current: None,
                told: Some(FailureKind::Box),
                reason: String::new(),
            },
            ..CheckinSession::default()
        },
    ];

    // Recovering box does not clear failure_told before FAILURE_SETTLE_MS.
    let (f_plans, settled) = plan_failures(&sessions, now);
    assert!(f_plans.is_empty());
    assert!(settled.is_empty());

    // After FAILURE_SETTLE_MS, failure clears.
    sessions[1].box_changed_ms = now - FAILURE_SETTLE_MS;
    let (f_plans2, settled2) = plan_failures(&sessions, now);
    assert!(f_plans2.is_empty());
    assert_eq!(settled2.get("child"), Some(&None));

    // Stalled child triggers check-in to root.
    sessions[1].failure.told = None;
    let c_plans = plan_checkins(&sessions, now);
    assert_eq!(c_plans.len(), 1);
    assert_eq!(c_plans[0].to, "root");
    assert_eq!(c_plans[0].told.get("child"), Some(&1));
    assert!(render_checkin(&c_plans[0].children).contains("g1"));

    // Escalation waits CHECKIN_ESCALATE_MS.
    sessions[1].report.told = 1;
    sessions[1].report.told_at_ms = now - CHECKIN_ESCALATE_MS + 1_000;
    assert!(plan_checkins(&sessions, now).is_empty());

    // Box failure produces immediate failure notice.
    sessions[1].failure.current = Some(FailureKind::Box);
    sessions[1].box_state = BoxState::Failed;
    sessions[1].failure.reason = "oom".to_owned();
    let (f_plans3, _) = plan_failures(&sessions, now);
    assert_eq!(f_plans3.len(), 1);
    assert!(render_failures(&f_plans3[0].failures).contains("its box failed"));
}

#[test]
fn render_box_update_and_posts() {
    let job = Responsibility {
        kind: ResponsibilityKind::ShellJob,
        id: "job_7f3b".to_owned(),
    };
    let turn = Responsibility {
        kind: ResponsibilityKind::Turn,
        id: "turn_a".to_owned(),
    };
    assert_eq!(box_update_notice(&[turn.clone()]), "");
    assert!(box_update_notice(&[turn, job]).contains("job_7f3b and your open turn end"));
    assert!(with_continue("Restarted.", true).contains("Continue the work"));
    assert_eq!(with_continue("Restarted.", false), "Restarted.");

    let started = render_session_started("g", "d", "b");
    assert_eq!(started, "Goal: g\n\nDone when: d\n\nb");

    let hook_post = PostCreated {
        text: "ci failed".to_owned(),
        home: Conversation::Feed,
        mentions: Vec::new(),
        context: String::new(),
        spoken: false,
        source: None,
        hook: "ci".to_owned(),
    };
    assert!(render_post(&hook_post).contains("<outside source=\"subscription:ci\">"));
}
