use crate::settle::{PendingChildWork, SettleInput, settle_turn};
use crate::types::{
    Conversation, Delivery, DeliveryState, DeliveryTiming, PostCreated, PostEvent, Principal,
    ReplyChannel, ReplyKind, SessionWaiting, Surface, TurnCause, TurnOutcome, WaitKind,
};
use crate::waiting::{HandlerRunState, WaitFact, session_waits};

fn taken(seq: u64, reply: ReplyChannel) -> Delivery {
    Delivery {
        seq,
        to: Principal::session("child"),
        surface: Surface::Feed,
        reply,
        wake: true,
        timing: DeliveryTiming::Immediate,
        state: DeliveryState::Taken,
        turn: Some("turn".to_owned()),
        meant_for: None,
        why: String::new(),
        steered: false,
        attachment_claimed: Default::default(),
    }
}

fn base_settle() -> SettleInput {
    SettleInput {
        session: "child".to_owned(),
        session_name: "child".to_owned(),
        turn_id: "turn".to_owned(),
        outcome: TurnOutcome::Completed,
        cause: TurnCause::None,
        final_text: String::new(),
        deferred_retry: false,
        no_reply_posts: false,
        shell_jobs: 0,
        turn_posts: Vec::new(),
        ended_posts: Vec::new(),
        current_wait: None,
        child_at_work: None,
        previous_owed: Vec::new(),
    }
}

#[test]
fn parity_end_post_links_final_channels_and_ignores_post_channel() {
    let parent = Principal::session("parent");
    let owner = Principal::Owner;
    let feed = Conversation::Feed;
    let dm = Conversation::Dm { session: "child".to_owned() };
    let mut ds = vec![
        taken(1, ReplyChannel { kind: ReplyKind::Final, target: Some(owner.clone()), home: feed.clone(), reply_to: String::new() }),
        taken(2, ReplyChannel { kind: ReplyKind::Final, target: Some(owner), home: dm, reply_to: String::new() }),
        taken(3, ReplyChannel { kind: ReplyKind::Post, target: Some(parent), home: feed, reply_to: String::new() }),
    ];
    let mut input = base_settle();
    input.ended_posts = vec!["reply".to_owned()];
    let out = settle_turn(&mut ds, &input);
    assert_eq!(out.replies.len(), 2);
    assert!(out.replies.iter().all(|r| r.posted == "reply"));
}

#[test]
fn parity_end_post_pays_session_debt_while_waiting() {
    let parent_ch = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(Principal::session("parent")),
        home: Conversation::Feed,
        reply_to: String::new(),
    };
    let mut ds = vec![taken(1, parent_ch.clone())];
    let mut first = base_settle();
    first.shell_jobs = 2;
    let out1 = settle_turn(&mut ds, &first);
    assert_eq!(out1.next_owed, vec![parent_ch.clone()]);
    assert_eq!(out1.waiting_notice.as_deref(), Some("child's turn ended; it is waiting for 2 jobs."));

    let mut second = base_settle();
    second.turn_id = "turn2".to_owned();
    second.shell_jobs = 1;
    second.ended_posts = vec!["answer".to_owned()];
    second.previous_owed = out1.next_owed;
    let out2 = settle_turn(&mut ds, &second);
    assert!(out2.next_owed.is_empty());
    assert_eq!(out2.replies.len(), 1);
    assert_eq!((&out2.replies[0].reply, out2.replies[0].posted.as_str()), (&parent_ch, "answer"));
}

#[test]
fn parity_turn_continued_past_post_and_no_reply_posts_ignores_posts() {
    let parent = Principal::session("parent");
    let ch = ReplyChannel { kind: ReplyKind::Final, target: Some(parent.clone()), home: Conversation::Feed, reply_to: String::new() };
    let mut ds = vec![taken(1, ch.clone())];
    let mut input = base_settle();
    input.final_text = "the answer".to_owned();
    let out = settle_turn(&mut ds, &input);
    assert_eq!((out.replies.len(), out.replies[0].posted.as_str()), (1, ""));

    let mut h_ds = vec![taken(1, ch)];
    let mut h_in = base_settle();
    h_in.no_reply_posts = true;
    h_in.turn_posts = vec![PostEvent {
        id: "p1".to_owned(), seq: 2, from: Principal::session("child"),
        post: PostCreated { text: "worker".to_owned(), home: Conversation::Feed, mentions: vec![parent], context: String::new(), spoken: false, source: None, hook: String::new(), attachments: Vec::new() },
    }];
    let h_out = settle_turn(&mut h_ds, &h_in);
    assert_eq!(h_out.replies[0].posted, "");
}

#[test]
fn parity_reply_waits_cases_and_stopped_or_failed_pays() {
    let ch = ReplyChannel { kind: ReplyKind::Final, target: Some(Principal::session("parent")), home: Conversation::Feed, reply_to: String::new() };

    let mut d_wait = vec![taken(1, ch.clone())];
    let mut in_wait = base_settle();
    in_wait.child_at_work = Some(PendingChildWork { count: 1, min_name: "grand".to_owned() });
    let o_wait = settle_turn(&mut d_wait, &in_wait);
    assert_eq!(o_wait.next_owed.len(), 1);
    assert_eq!(o_wait.waiting_notice.as_deref(), Some("child's turn ended; it is waiting for child grand."));

    let mut d_stop = vec![taken(1, ch.clone())];
    let mut in_stop = base_settle();
    in_stop.outcome = TurnOutcome::Stopped;
    in_stop.shell_jobs = 1;
    let o_stop = settle_turn(&mut d_stop, &in_stop);
    assert!(o_stop.next_owed.is_empty() && o_stop.waiting_notice.is_none());

    let mut d_fail = vec![taken(1, ch)];
    let mut in_fail = base_settle();
    in_fail.outcome = TurnOutcome::Failed;
    in_fail.shell_jobs = 1;
    let o_fail = settle_turn(&mut d_fail, &in_fail);
    assert!(o_fail.next_owed.is_empty() && o_fail.waiting_notice.is_none());
    assert_eq!(d_fail[0].state, DeliveryState::Read);
    assert_eq!(o_fail.replies.len(), 1);

    let mut d_out_limit = vec![taken(1, ReplyChannel::none())];
    let mut in_out = base_settle();
    in_out.outcome = TurnOutcome::Failed;
    in_out.cause = TurnCause::OutputLimit;
    let _ = settle_turn(&mut d_out_limit, &in_out);
    assert_eq!(d_out_limit[0].state, DeliveryState::Read);
}

#[test]
fn parity_waiting_reasons_clearing_and_visual_fixture() {
    let mk = |id: &str, parent: Option<&str>, jobs: usize, owner: usize, running: bool, handler: HandlerRunState| WaitFact {
        id: id.to_owned(), parent: parent.map(str::to_owned), name: id.to_owned(),
        jobs, owner_pending: owner, turn_running: running, handler,
    };
    let facts = vec![
        mk("root", None, 0, 0, true, HandlerRunState::None),
        mk("jobs", Some("root"), 2, 0, false, HandlerRunState::None),
        mk("lead", Some("root"), 0, 0, false, HandlerRunState::None),
        mk("worker", Some("lead"), 0, 0, true, HandlerRunState::None),
        mk("starter", Some("root"), 0, 0, false, HandlerRunState::None),
        mk("crew", Some("starter"), 0, 0, false, HandlerRunState::Running { name: "review-sweep".to_owned() }),
        mk("ask", Some("root"), 0, 1, false, HandlerRunState::None),
        mk("idle", Some("root"), 0, 0, false, HandlerRunState::None),
    ];
    let waits = session_waits(&facts);
    assert_eq!(waits.get("jobs"), Some(&SessionWaiting { kind: WaitKind::Jobs, count: 2, name: String::new() }));
    assert_eq!(waits.get("lead"), Some(&SessionWaiting { kind: WaitKind::Children, count: 1, name: "worker".to_owned() }));
    assert_eq!(waits.get("starter"), Some(&SessionWaiting { kind: WaitKind::Handler, count: 1, name: "review-sweep".to_owned() }));
    assert_eq!(waits.get("ask"), Some(&SessionWaiting { kind: WaitKind::Owner, count: 1, name: String::new() }));
    assert!(!waits.contains_key("root") && !waits.contains_key("idle"));
}

#[test]
fn parity_waiting_turn_keeps_owner_in_replies_owed_until_non_waiting_turn() {
    let owner_ch = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(Principal::Owner),
        home: Conversation::Feed,
        reply_to: String::new(),
    };
    let mut ds = vec![taken(1, owner_ch.clone())];
    let mut first = base_settle();
    first.shell_jobs = 1;
    let out1 = settle_turn(&mut ds, &first);
    assert_eq!(out1.next_owed, vec![owner_ch.clone()]);
    assert_eq!(
        out1.waiting_notice.as_deref(),
        Some("child's turn ended; it is waiting for 1 job.")
    );

    let mut second = base_settle();
    second.turn_id = "turn2".to_owned();
    second.final_text = "all done".to_owned();
    second.previous_owed = out1.next_owed;
    let out2 = settle_turn(&mut ds, &second);
    assert!(out2.next_owed.is_empty());
    assert!(out2.waiting_notice.is_none());
    assert_eq!(out2.replies.len(), 1);
    assert_eq!(out2.replies[0].reply, owner_ch);
}

#[test]
fn deferred_settlement_carries_owed_replies_without_replaying_claimed_inputs() {
    let reply = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(Principal::Owner),
        home: Conversation::Dm { session: "child".to_owned() },
        reply_to: String::new(),
    };
    for (outcome, cause) in [
        (TurnOutcome::Failed, TurnCause::None),
        (TurnOutcome::Failed, TurnCause::InputUnsent),
        (TurnOutcome::Stopped, TurnCause::None),
    ] {
        let mut deliveries = vec![taken(1, reply.clone())];
        let mut input = base_settle();
        input.deferred_retry = true;
        input.outcome = outcome;
        input.cause = cause;
        let output = settle_turn(&mut deliveries, &input);
        assert_eq!(deliveries[0].state, DeliveryState::Read);
        assert!(output.replies.is_empty() && output.waiting_notice.is_none());
        assert_eq!(output.next_owed.as_slice(), std::slice::from_ref(&reply));
    }
}
