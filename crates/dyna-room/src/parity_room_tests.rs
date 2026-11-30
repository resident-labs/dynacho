use std::collections::{HashMap, HashSet};

use crate::deliver::{DeliveryInput, Destination, Recipient, final_replies, posts_for_replies};
use crate::render::{box_update_notice, render_post, responsibility_name, with_continue};
use crate::tree::{Node, Tree};
use crate::types::{
    Conversation, CrossRoomSource, Delivery, DeliveryState, PostCreated, PostEvent, Principal,
    ReplyChannel, ReplyKind, Responsibility, ResponsibilityKind, Surface,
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
            has_mentions: true, home, reply_to: reply_to.to_owned(),
        });
        assert_eq!((got.len(), got[0].reply.kind, got[0].reply.reply_to.as_str(), got[0].wake), (1, want_kind, want_reply_to, true));
    }

    assert!(Tree::new(Vec::new()).deliveries(&DeliveryInput {
        event_id: "e".to_owned(), seq: 1, from: owner.clone(), surface: Surface::Feed,
        recipients: Vec::new(), has_mentions: false, home: feed.clone(), reply_to: String::new(),
    }).is_empty());
    assert!(tree.deliveries(&DeliveryInput {
        event_id: "e".to_owned(), seq: 1, from: owner, surface: Surface::Feed,
        recipients: Vec::new(), has_mentions: true, home: feed, reply_to: String::new(),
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
        wake: true, state: DeliveryState::Read, turn: None, queue: None, meant_for: None, why: String::new(), steered: false,
    };
    let inputs = vec![mk_in(owner.clone(), feed.clone())];
    let to_lead = PostEvent {
        id: "to-lead".to_owned(), seq: 2, from: root.clone(),
        post: PostCreated { text: "hi".to_owned(), home: feed.clone(), mentions: vec![lead], context: String::new(), spoken: false, source: None, hook: String::new() },
    };
    assert!(posts_for_replies(&inputs, std::slice::from_ref(&to_lead), "root").is_empty());
    let to_owner = PostEvent {
        id: "to-owner".to_owned(), seq: 3, from: root.clone(),
        post: PostCreated { text: "hi".to_owned(), home: feed.clone(), mentions: Vec::new(), context: String::new(), spoken: false, source: None, hook: String::new() },
    };
    let got = posts_for_replies(&inputs, &[to_lead, to_owner], "root");
    assert_eq!(got.get(&Destination { target: owner, home: feed.clone() }).map(String::as_str), Some("to-owner"));

    let parent = Principal::session("parent");
    let home_inputs = vec![mk_in(parent.clone(), feed.clone()), mk_in(parent.clone(), dm.clone())];
    let home_posts = vec![
        PostEvent { id: "right".to_owned(), seq: 1, from: Principal::session("child"), post: PostCreated { text: "a".to_owned(), home: feed.clone(), mentions: vec![parent.clone()], context: String::new(), spoken: false, source: None, hook: String::new() } },
        PostEvent { id: "wrong".to_owned(), seq: 2, from: Principal::session("child"), post: PostCreated { text: "b".to_owned(), home: dm.clone(), mentions: vec![parent.clone()], context: String::new(), spoken: false, source: None, hook: String::new() } },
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
    assert!(with_continue("Your box restarted on the current version.", true).contains("Continue the work"));

    let cross = PostCreated {
        text: "from other".to_owned(), home: Conversation::Feed, mentions: Vec::new(),
        context: String::new(), spoken: false, hook: String::new(),
        source: Some(CrossRoomSource { room: "r2".to_owned(), room_name: "ops".to_owned(), session_name: "root".to_owned() }),
    };
    assert_eq!(
        render_post(&cross),
        "<outside source=\"room ops\" author=\"root\">\nfrom other\n</outside>"
    );
}
