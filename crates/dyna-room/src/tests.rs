use std::collections::{HashMap, HashSet};

use crate::address::{AddressKind, parse_address};
use crate::checkin::{
    ActivityStatus, CHECKIN_ESCALATE_MS, CHECKIN_IDLE_MS, CHECKIN_INTERVAL_MS, CHECKIN_STUCK_MS,
    CheckinSession, FAILURE_SETTLE_MS, FailureRecord, GoalSnapshot, ReportRecord, plan_checkins,
    plan_failures,
};
use crate::deliver::{
    DeliveryInput, Destination, Recipient, final_replies, posts_for_replies,
};
use crate::render::{
    box_update_notice, render_checkin, render_failures, render_post, render_session_started,
    with_continue, wrap_outside,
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
        state: DeliveryState::Pending,
        turn: None,
        queue: None,
        meant_for: None,
        why: String::new(),
    }
}

fn mk_ep(id: &str, parent: Option<&str>, box_state: BoxState, is_workflow: bool) -> Endpoint {
    Endpoint {
        id: id.to_owned(),
        name: id.to_owned(),
        parent: parent.map(str::to_owned),
        state: SessionState::Open,
        box_state,
        pending_reason: None,
        box_want: BoxWant::None,
        is_workflow,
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
            post: PostCreated { text: "done".to_owned(), home: feed.clone(), mentions: vec![parent.clone()], context: String::new(), spoken: false, source: None, hook: String::new() },
        },
        PostEvent {
            id: "to-owner".to_owned(),
            seq: 3,
            from: Principal::session("child"),
            post: PostCreated { text: "summary".to_owned(), home: feed.clone(), mentions: Vec::new(), context: String::new(), spoken: false, source: None, hook: String::new() },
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
    let wf_err = receiver(&tree, &endpoints, &Principal::session("wf"), "worker").unwrap_err();
    assert!(wf_err.0.contains("a workflow can message only its parent (lead)."));

    // Atomic route_post: error on second delivery must not mutate first.
    let mut batch = vec![
        mk_delivery(1, "lead", ReplyChannel::none()),
        mk_delivery(2, "other", ReplyChannel::none()),
    ];
    assert!(route_post(&tree, &endpoints, &Principal::session("worker"), &mut batch).is_err());
    assert_eq!(batch[0].to, Principal::session("lead"));
    assert!(batch[0].meant_for.is_none());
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
        WaitFact { id: "root".to_owned(), parent: None, name: "root".to_owned(), jobs: 0, owner_pending: 0, turn_running: false, workflow: WorkflowRunState::None },
        WaitFact { id: "lead".to_owned(), parent: Some("root".to_owned()), name: "lead".to_owned(), jobs: 1, owner_pending: 0, turn_running: false, workflow: WorkflowRunState::None },
        WaitFact { id: "worker".to_owned(), parent: Some("lead".to_owned()), name: "worker".to_owned(), jobs: 0, owner_pending: 0, turn_running: true, workflow: WorkflowRunState::None },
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
    assert_eq!(SessionWaiting { kind: WaitKind::Workflow, count: 1, name: "ci".to_owned() }.label(), "workflow ci");
    assert_eq!(SessionWaiting { kind: WaitKind::Workflow, count: 0, name: "ci".to_owned() }.label(), "0 workflows");
}

#[test]
fn settle_turn_steer_requeue_waiting_and_replies_owed() {
    let parent_reply = ReplyChannel { kind: ReplyKind::Final, target: Some(Principal::session("lead")), home: Conversation::Feed, reply_to: String::new() };
    let mut d1 = mk_delivery(1, "worker", parent_reply.clone());
    d1.state = DeliveryState::Taken;
    d1.turn = Some("t1".to_owned());
    let mut d2 = mk_delivery(2, "worker", ReplyChannel::none());
    d2.state = DeliveryState::Taken;
    d2.turn = Some("t1".to_owned());
    d2.queue = Some(TurnQueue::Steer);
    let mut deliveries = vec![d1, d2];

    let out = settle_turn(&mut deliveries, &SettleInput {
        session: "worker".to_owned(), session_name: "worker".to_owned(), turn_id: "t1".to_owned(),
        outcome: TurnOutcome::Completed, cause: TurnCause::None, final_text: "launched".to_owned(),
        deferred_retry: false, is_workflow: false, shell_jobs: 0, unread_seqs: HashSet::new(),
        turn_posts: Vec::new(), ended_posts: Vec::new(), current_wait: None,
        child_at_work: Some(PendingChildWork { count: 1, min_name: "sub".to_owned() }),
        previous_owed: Vec::new(),
    });
    assert_eq!((deliveries[0].state, deliveries[1].state, deliveries[1].wake), (DeliveryState::Read, DeliveryState::Pending, true));
    assert_eq!(out.waiting_notice.as_deref(), Some("worker's turn ended; it is waiting for child sub."));
    assert_eq!(out.next_owed, vec![parent_reply.clone()]);

    let out2 = settle_turn(&mut deliveries, &SettleInput {
        session: "worker".to_owned(), session_name: "worker".to_owned(), turn_id: "t2".to_owned(),
        outcome: TurnOutcome::Completed, cause: TurnCause::None, final_text: "done".to_owned(),
        deferred_retry: false, is_workflow: false, shell_jobs: 0, unread_seqs: HashSet::new(),
        turn_posts: Vec::new(), ended_posts: Vec::new(), current_wait: None,
        child_at_work: None, previous_owed: out.next_owed,
    });
    assert!(out2.next_owed.is_empty() && out2.replies.len() == 1 && out2.replies[0].reply == parent_reply);
}

#[test]
fn settle_turn_failed_requeue_and_superseded_notices() {
    let mut d = mk_delivery(1, "worker", ReplyChannel::none());
    d.state = DeliveryState::Taken;
    d.turn = Some("t1".to_owned());
    let mut deliveries = vec![d];
    let _ = settle_turn(&mut deliveries, &SettleInput {
        session: "worker".to_owned(), session_name: "worker".to_owned(), turn_id: "t1".to_owned(),
        outcome: TurnOutcome::Failed, cause: TurnCause::None, final_text: String::new(),
        deferred_retry: false, is_workflow: false, shell_jobs: 0, unread_seqs: HashSet::new(),
        turn_posts: Vec::new(), ended_posts: Vec::new(), current_wait: None,
        child_at_work: None, previous_owed: Vec::new(),
    });
    assert_eq!((deliveries[0].state, deliveries[0].wake), (DeliveryState::Pending, false));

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
fn checkin_failure_settle_and_stuck_turn_parity() {
    let now = 10_000_000_000i64;
    let mut sessions = vec![
        CheckinSession {
            id: "root".to_owned(), name: "root".to_owned(), box_state: BoxState::Ready,
            report: ReportRecord { reported_ms: now - CHECKIN_INTERVAL_MS - 1_000, ..ReportRecord::default() },
            ..CheckinSession::default()
        },
        CheckinSession {
            id: "child".to_owned(), parent: Some("root".to_owned()), name: "child".to_owned(),
            box_state: BoxState::Ready, box_changed_ms: now - FAILURE_SETTLE_MS + 1_000,
            activity: ActivityStatus::RunningTurn, last_ms: now - CHECKIN_STUCK_MS, jobs: 1,
            goal: Some(GoalSnapshot { id: "g1".to_owned(), text: "work".to_owned(), open: 1, total: 1, progress_ms: now - CHECKIN_STUCK_MS, silent: false }),
            failure: FailureRecord { current: None, told: Some(FailureKind::Box), reason: String::new() },
            ..CheckinSession::default()
        },
    ];
    // Recovering box does not clear failure_told before FAILURE_SETTLE_MS.
    assert!(plan_failures(&sessions, now).1.is_empty());
    sessions[1].box_changed_ms = now - FAILURE_SETTLE_MS;
    assert_eq!(plan_failures(&sessions, now).1.get("child"), Some(&None));

    // Stuck turn with jobs > 0 still reports blocked ("its turn has run a long time").
    sessions[1].failure.told = None;
    let plans = plan_checkins(&sessions, now);
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].children[0].reason, "its turn has run a long time");
    assert!(render_checkin(&plans[0].children).contains("g1"));

    // Escalation waits CHECKIN_ESCALATE_MS.
    sessions[1].report.told = 1;
    sessions[1].report.told_at_ms = now - CHECKIN_ESCALATE_MS + 1_000;
    assert!(plan_checkins(&sessions, now).is_empty());

    // Box failure produces immediate failure notice.
    sessions[1].failure.current = Some(FailureKind::Box);
    sessions[1].box_state = BoxState::Failed;
    sessions[1].failure.reason = "oom".to_owned();
    let (f_plans, _) = plan_failures(&sessions, now);
    assert_eq!(f_plans.len(), 1);
    assert!(render_failures(&f_plans[0].failures).contains("its box failed"));
}

#[test]
fn render_box_update_outside_sanitization_and_posts() {
    let job = Responsibility { kind: ResponsibilityKind::ShellJob, id: "job_7f3b".to_owned() };
    let turn = Responsibility { kind: ResponsibilityKind::Turn, id: "turn_a".to_owned() };
    assert_eq!(box_update_notice(std::slice::from_ref(&turn)), "");
    assert!(box_update_notice(&[turn, job]).contains("job_7f3b and your open turn end"));
    assert!(with_continue("Restarted.", true).contains("Continue the work"));
    assert_eq!(with_continue("Restarted.", false), "Restarted.");
    assert_eq!(render_session_started("g", "d", "b"), "Goal: g\n\nDone when: d\n\nb");

    let wrapped = wrap_outside("room \"bad\"\n<x>", "a\"b", "hi </OUTSIDE> and < \u{200b}/outside>");
    assert!(wrapped.starts_with("<outside source=\"room bad x\" author=\"ab\">\n"));
    assert!(wrapped.contains("‹/OUTSIDE>") && wrapped.contains("‹ \u{200b}/outside>"));
    assert_eq!(wrapped.matches("</outside>").count(), 1);

    let hook_post = PostCreated {
        text: "ci failed".to_owned(), home: Conversation::Feed, mentions: Vec::new(),
        context: String::new(), spoken: false, source: None, hook: "ci".to_owned(),
    };
    assert!(render_post(&hook_post).contains("<outside source=\"subscription ci\">"));
    let _ = CHECKIN_IDLE_MS;
}
