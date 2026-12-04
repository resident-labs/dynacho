use super::*;

use dyna_room::api::FeedEntry;
use dyna_room::time::Clock;
use dyna_room::types::Conversation;
use nacho_contracts::ui::{UiNode, UiTone};

use super::feed_tail::feed_rows;
use super::room_feed::{NOW_MS, owner_entry};
use crate::chat::{event_run, notice};
use crate::ui_feed;

fn clock() -> Clock {
    Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    }
}

fn engine_entry(seq: u64, id: &str, text: &str, mentions: Vec<Principal>) -> FeedEntry {
    let mut entry = owner_entry(seq, NOW_MS, mentions);
    entry.id = id.to_owned();
    entry.from = Principal::Engine;
    entry.post.text = text.to_owned();
    entry
}

fn service_entry(seq: u64, id: &str, name: &str, text: &str) -> FeedEntry {
    let mut entry = owner_entry(seq, NOW_MS, Vec::new());
    entry.id = id.to_owned();
    entry.from = Principal::Service {
        name: name.to_owned(),
    };
    entry.post.text = text.to_owned();
    entry
}

fn wrapper_children(node: &UiNode) -> &[UiNode] {
    let UiNode::Box { style, children } = node else {
        panic!("expected tight event-run wrapper, got {node:?}");
    };
    assert_eq!(style.gap, Some(2));
    assert_eq!(style.hover_group, None);
    assert!(style.animation.is_some());
    children.as_slice()
}

fn folded_group(node: &UiNode) -> (&str, &str, &[UiNode]) {
    let [
        UiNode::Collapsible {
            id,
            title,
            icon,
            tone,
            default_open,
            children,
            ..
        },
    ] = wrapper_children(node)
    else {
        panic!("expected single folded collapsible in wrapper, got {node:?}");
    };
    assert_eq!(icon.as_deref(), Some("info"));
    assert_eq!(*tone, UiTone::Muted);
    assert!(!default_open);
    (id.as_str(), title.as_str(), children.as_slice())
}

#[test]
fn one_and_two_events_stay_visible_in_one_tight_muted_wrapper() {
    let e1 = engine_entry(1, "ev-1", "job started", vec![Principal::session("root")]);
    let e2 = engine_entry(2, "ev-2", "job finished\nstdout", Vec::new());

    let one = ui_feed::build(std::slice::from_ref(&e1), &[], clock());
    assert_eq!(one.len(), 1);
    let one_children = wrapper_children(&one[0]);
    assert_eq!(one_children.len(), 1);
    let one_json = serde_json::to_string(&one_children[0]).unwrap();
    assert!(!one_json.contains("\"type\":\"collapsible\""));
    assert!(one_json.contains("\"tone\":\"muted\""));
    assert!(!one_json.contains("\"tone\":\"default\""));

    let two = ui_feed::build(&[e1, e2], &[], clock());
    assert_eq!(two.len(), 1);
    let two_children = wrapper_children(&two[0]);
    assert_eq!(two_children.len(), 2);
    let UiNode::Collapsible {
        id,
        tone,
        children: body,
        ..
    } = &two_children[1]
    else {
        panic!("expected expandable child notice");
    };
    assert_eq!(id, "feed-notice-ev-2");
    assert_eq!(*tone, UiTone::Muted);
    assert_eq!(
        body.as_slice(),
        &[UiNode::Code {
            value: "job finished\nstdout".to_owned(),
            language: None,
        }]
    );
}

#[test]
fn three_plus_events_fold_with_persistent_group_id_and_expandable_children() {
    let e1 = engine_entry(1, "ev-a", "turn ended", Vec::new());
    let e2 = engine_entry(2, "ev-b", "job ended\nfull log", Vec::new());
    let e3 = service_entry(3, "ev-c", "github", "PR #477 updated");
    let e4 = engine_entry(4, "ev-d", "waiting for child", Vec::new());

    let at3 = ui_feed::build(&[e1.clone(), e2.clone(), e3.clone()], &[], clock());
    assert_eq!(at3.len(), 1);
    let (id3, title3, children3) = folded_group(&at3[0]);
    assert_eq!(id3, "feed-events-ev-a");
    assert_eq!(title3, "3 events · github · PR #477 updated");
    assert_eq!(children3.len(), 3);

    let at4 = ui_feed::build(&[e1, e2, e3, e4], &[], clock());
    assert_eq!(at4.len(), 1);
    let (id4, title4, children4) = folded_group(&at4[0]);
    assert_eq!(id4, id3);
    assert_eq!(title4, "4 events · waiting for child");
    assert_eq!(children4.len(), 4);
    let UiNode::Collapsible { id: child_id, .. } = &children4[1] else {
        panic!("expected independently expandable second child");
    };
    assert_eq!(child_id, "feed-notice-ev-b");
}

#[test]
fn event_run_growth_keeps_neighboring_posts_at_identical_slots() {
    let before = owner_entry(1, NOW_MS, Vec::new());
    let after = owner_entry(10, NOW_MS, Vec::new());
    let e1 = engine_entry(2, "ev-2", "one", Vec::new());
    let e2 = engine_entry(3, "ev-3", "two", Vec::new());
    let e3 = engine_entry(4, "ev-4", "three", Vec::new());
    let e4 = engine_entry(5, "ev-5", "four", Vec::new());

    let r1 = ui_feed::build(&[before.clone(), e1.clone(), after.clone()], &[], clock());
    let r2 = ui_feed::build(
        &[before.clone(), e1.clone(), e2.clone(), after.clone()],
        &[],
        clock(),
    );
    let r3 = ui_feed::build(
        &[
            before.clone(),
            e1.clone(),
            e2.clone(),
            e3.clone(),
            after.clone(),
        ],
        &[],
        clock(),
    );
    let r4 = ui_feed::build(&[before, e1, e2, e3, e4, after], &[], clock());

    for rows in [&r1, &r2, &r3, &r4] {
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], r1[0]);
        assert_eq!(rows[2], r1[2]);
        let _ = wrapper_children(&rows[1]);
    }
    assert_eq!(wrapper_children(&r2[1]).len(), 2);
    let (id3, _, _) = folded_group(&r3[1]);
    let (id4, _, _) = folded_group(&r4[1]);
    assert_eq!(id3, "feed-events-ev-2");
    assert_eq!(id4, id3);
}

#[test]
fn posts_break_event_runs_and_hidden_dms_do_not() {
    let e1 = engine_entry(1, "ev-1", "one", Vec::new());
    let e2 = engine_entry(2, "ev-2", "two", Vec::new());
    let post = owner_entry(3, NOW_MS, Vec::new());
    let e3 = engine_entry(4, "ev-4", "three", Vec::new());
    let e4 = engine_entry(5, "ev-5", "four", Vec::new());

    let split = ui_feed::build(
        &[e1.clone(), e2.clone(), post, e3.clone(), e4],
        &[],
        clock(),
    );
    assert_eq!(split.len(), 3);
    assert_eq!(wrapper_children(&split[0]).len(), 2);
    assert_eq!(wrapper_children(&split[2]).len(), 2);

    let mut dm = owner_entry(3, NOW_MS, vec![Principal::session("root")]);
    dm.surface = Surface::Dm;
    dm.post.home = Conversation::Dm {
        session: "root".to_owned(),
    };
    let joined = ui_feed::build(&[e1, dm, e2, e3], &[], clock());
    assert_eq!(joined.len(), 1);
    let (id, title, children) = folded_group(&joined[0]);
    assert_eq!(id, "feed-events-ev-1");
    assert_eq!(title, "3 events · three");
    assert_eq!(children.len(), 3);
}

#[test]
fn separate_rooms_with_equal_seq_get_distinct_event_group_ids() {
    let room_a = [
        engine_entry(1, "ev-room-a-1", "a1", Vec::new()),
        engine_entry(2, "ev-room-a-2", "a2", Vec::new()),
        engine_entry(3, "ev-room-a-3", "a3", Vec::new()),
    ];
    let room_b = [
        engine_entry(1, "ev-room-b-1", "b1", Vec::new()),
        engine_entry(2, "ev-room-b-2", "b2", Vec::new()),
        engine_entry(3, "ev-room-b-3", "b3", Vec::new()),
    ];
    let rows_a = ui_feed::build(&room_a, &[], clock());
    let rows_b = ui_feed::build(&room_b, &[], clock());
    let (id_a, _, _) = folded_group(&rows_a[0]);
    let (id_b, _, _) = folded_group(&rows_b[0]);
    assert_eq!(id_a, "feed-events-ev-room-a-1");
    assert_eq!(id_b, "feed-events-ev-room-b-1");
    assert_ne!(id_a, id_b);
}

#[tokio::test]
async fn rolling_cutoff_trims_event_run_head_and_keeps_new_group_id_stable() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    for n in 1..=50 {
        let body = json!({"room_id": room_id, "text": format!("evt-{n:03}")});
        let _ = link_call(&host, "post_notice", body).await.unwrap();
    }
    let before = feed_rows(&host).await;
    let (before_id, _, _) = folded_group(before.last().unwrap());

    for n in 51..=105 {
        let body = json!({"room_id": room_id, "text": format!("evt-{n:03}")});
        let _ = link_call(&host, "post_notice", body).await.unwrap();
    }
    while rooms::read_feed(&host, room_id, 0, None)
        .await
        .unwrap()
        .last()
        .unwrap()
        .seq
        .saturating_sub(49)
        % 50
        == 0
    {
        let body = json!({"room_id": room_id, "text": "evt-step"});
        let _ = link_call(&host, "post_notice", body).await.unwrap();
    }
    let after = feed_rows(&host).await;
    let (after_id, _, _) = folded_group(after.last().unwrap());
    assert_ne!(after_id, before_id);

    let body = json!({"room_id": room_id, "text": "evt-grown"});
    let _ = link_call(&host, "post_notice", body).await.unwrap();
    let grown = feed_rows(&host).await;
    let (grown_id, grown_title, _) = folded_group(grown.last().unwrap());
    assert_eq!(grown_id, after_id);
    assert!(grown_title.ends_with("· evt-grown"));
}

#[test]
fn event_run_handles_empty_input_and_session_notice_keeps_default_tone() {
    assert!(event_run::render("id".to_owned(), "x", Vec::new()).is_none());
    let session = notice::engine_notice("session-1".to_owned(), None, "head\nbody");
    let UiNode::Collapsible { tone, .. } = session else {
        panic!("expected collapsible session notice");
    };
    assert_eq!(tone, UiTone::Default);
}
