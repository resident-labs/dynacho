use super::*;

use dyna_room::api::FeedEntry;
use dyna_room::time::Clock;
use nacho_contracts::ui::{OverflowMode, PositionSpec, UiNode, UiTone};

use super::feed_tail::feed_rows;
use super::room_feed::{NOW_MS, owner_entry, row_with};
use crate::ui_feed;

fn event_entry(from: Principal, text: &str) -> FeedEntry {
    let mut entry = owner_entry(1, NOW_MS, Vec::new());
    entry.from = from;
    entry.post.text = text.to_owned();
    entry
}

fn unwrap_collapsible(row: &UiNode) -> &UiNode {
    match row {
        UiNode::Collapsible { .. } => row,
        UiNode::Box { children, .. } if children.len() == 1 => match &children[0] {
            node @ UiNode::Collapsible { .. } => node,
            other => panic!("expected collapsible child, got {other:?}"),
        },
        other => panic!("expected collapsible row, got {other:?}"),
    }
}

fn assert_code_notice(
    row: &UiNode,
    expected_title: &str,
    expected_trailing: Option<&str>,
    expected_body: &str,
) -> String {
    let UiNode::Collapsible {
        id,
        title,
        subtitle,
        trailing,
        icon,
        tone,
        default_open,
        children,
        ..
    } = unwrap_collapsible(row)
    else {
        unreachable!();
    };
    assert_eq!(title, expected_title);
    assert_eq!(subtitle, &None);
    assert_eq!(trailing.as_deref(), expected_trailing);
    assert_eq!(icon.as_deref(), Some("info"));
    assert_eq!(*tone, UiTone::Default);
    assert!(!default_open);
    assert_eq!(
        children.as_slice(),
        &[UiNode::Code {
            value: expected_body.to_owned(),
            language: None,
        }]
    );
    id.clone()
}

#[test]
fn a_follow_on_line_shows_its_minute_only_when_it_differs() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let run = [
        owner_entry(1, NOW_MS, Vec::new()),
        owner_entry(2, NOW_MS + 20_000, Vec::new()),
        owner_entry(3, NOW_MS + 60_000, Vec::new()),
    ];
    let rows = ui_feed::build(&run, &[], clock);
    assert_eq!(rows.len(), 1);
    let lines = serde_json::to_value(&rows[0]).unwrap()["children"].clone();
    let same = lines[1]["children"][0].clone();
    assert_eq!(same["children"], json!([]));
    let next = serde_json::to_string(&lines[2]["children"][0]).unwrap();
    assert!(next.contains("\"value\":\"10:14\""));
    assert!(next.contains("\"reveal_on_hover_group\":\"post-3\""));
}

#[test]
fn the_action_bar_straddles_the_row_top_beside_the_text() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let run = [
        owner_entry(1, NOW_MS, Vec::new()),
        owner_entry(2, NOW_MS, Vec::new()),
    ];
    let rows = ui_feed::build(&run, &[], clock);
    let lines = serde_json::to_value(&rows[0]).unwrap()["children"].clone();
    let straddle = PositionSpec::Absolute {
        top: Some(-14),
        right: Some(0),
        bottom: None,
        left: None,
    };
    for line in lines.as_array().unwrap() {
        let parts = line["children"].as_array().unwrap();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[2]["style"]["width"], 36);
        assert_eq!(parts[2]["children"], json!([]));
        assert_eq!(parts[3]["style"]["position"], json!(straddle));
    }
}

#[tokio::test]
async fn an_engine_notice_is_a_collapsed_disclosure_naming_its_target() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root = &created.root_session;
    host.set_selection(Some(room_id.as_str()), None);
    for (text, target) in [("room notice", None), ("wake up", Some(&root.id))] {
        let body = json!({"room_id": room_id, "text": text, "target_session_id": target});
        let _ = link_call(&host, "post_notice", body).await.unwrap();
    }
    let rows = feed_rows(&host).await;
    let (plain_row, plain_json) = row_with(&rows, "room notice");
    let plain_id = assert_code_notice(&plain_row, "room notice", None, "room notice");
    assert!(plain_id.starts_with("feed-notice-"));
    assert!(!plain_json.contains("\"tooltip\":\"Copy\""));

    let (targeted_row, _) = row_with(&rows, "wake up");
    let expected_to = format!("→ {}", root.name);
    let targeted_id = assert_code_notice(&targeted_row, "wake up", Some(&expected_to), "wake up");
    assert!(targeted_id.starts_with("feed-notice-"));
    assert_ne!(plain_id, targeted_id);
}

#[test]
fn a_service_entry_is_named_with_its_own_icon() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let github = Principal::Service {
        name: "github".to_owned(),
    };
    let checkins = Principal::Service {
        name: "checkins".to_owned(),
    };
    let entries = [
        event_entry(github, "PR opened: https://github.com/o/r/pull/1"),
        event_entry(checkins, "check-in due"),
    ];
    let rows = ui_feed::build(&entries, &[], clock);
    assert_eq!(rows.len(), 2);
    let pr = serde_json::to_string(&rows[0]).unwrap();
    assert!(pr.contains("\"name\":\"github\""));
    assert!(pr.contains("\"value\":\"github\""));
    assert!(pr.contains("\"value\":\"· PR opened: https://github.com/o/r/pull/1\""));
    assert!(!pr.contains("\"type\":\"collapsible\""));
    assert!(!pr.contains("\"tooltip\":\"Copy\""));
    assert!(!pr.contains(&clock.stamp(NOW_MS)));
    let other = serde_json::to_string(&rows[1]).unwrap();
    assert!(other.contains("\"name\":\"info\""));
    assert!(other.contains("\"value\":\"checkins\""));
    assert!(!other.contains("\"type\":\"collapsible\""));
}

#[test]
fn an_engine_notice_to_the_owner_alone_names_no_one() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let mut paused = event_entry(Principal::Engine, "dyna3 paused");
    paused.post.mentions = vec![Principal::Owner];
    let rows = ui_feed::build(&[paused], &[], clock);
    let id = assert_code_notice(&rows[0], "dyna3 paused", None, "dyna3 paused");
    assert_eq!(id, "feed-notice-1");
    assert!(!serde_json::to_string(&rows[0]).unwrap().contains('→'));
}

#[test]
fn multiline_engine_notice_uses_first_raw_line_and_expands_full_text() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let long_first = format!(
        "Job j42 finished (exit 0): {}",
        "a-very-long-command-argument".repeat(4)
    );
    let body = format!("{long_first}\n  stdout line 1\n\tstdout line 2");
    let mut entry = event_entry(Principal::Engine, &body);
    entry.seq = 7;

    let leading_blank = "\n\n  First non-empty line  \nsecond line";
    let mut blank_lead = event_entry(Principal::Engine, leading_blank);
    blank_lead.seq = 8;

    let mut empty = event_entry(Principal::Engine, "   \n\t ");
    empty.seq = 9;

    let rows = ui_feed::build(&[entry, blank_lead, empty], &[], clock);
    assert_eq!(rows.len(), 3);
    assert_eq!(
        assert_code_notice(&rows[0], &long_first, None, &body),
        "feed-notice-7"
    );
    assert_eq!(
        assert_code_notice(&rows[1], "First non-empty line", None, leading_blank),
        "feed-notice-8"
    );
    assert_eq!(
        assert_code_notice(&rows[2], "Engine notice", None, "   \n\t "),
        "feed-notice-9"
    );
}

#[test]
fn tall_engine_notice_wraps_code_body_in_bounded_vertical_scroll() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let text = (1..=24)
        .map(|n| format!("output line {n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut entry = event_entry(Principal::Engine, &text);
    entry.seq = 12;

    let rows = ui_feed::build(&[entry], &[], clock);
    let UiNode::Collapsible {
        id,
        title,
        default_open,
        children,
        ..
    } = unwrap_collapsible(&rows[0])
    else {
        unreachable!();
    };
    assert_eq!(id, "feed-notice-12");
    assert_eq!(title, "output line 01");
    assert!(!default_open);
    assert_eq!(children.len(), 1);
    let UiNode::Box {
        style,
        children: inner,
    } = &children[0]
    else {
        panic!("expected bounded scroll box for tall notice");
    };
    assert_eq!(style.height, Some(320));
    assert_eq!(style.overflow, Some(OverflowMode::ScrollY));
    assert_eq!(
        inner.as_slice(),
        &[UiNode::Code {
            value: text,
            language: None,
        }]
    );
}

#[test]
fn mixed_feed_keeps_distinct_engine_ids_and_non_engine_rows() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let owner = owner_entry(1, NOW_MS, Vec::new());
    let mut first_notice = event_entry(Principal::Engine, "notice one\ndetail");
    first_notice.seq = 2;
    let mut second_notice = event_entry(Principal::Engine, "notice two\ndetail");
    second_notice.seq = 3;
    let mut service = event_entry(
        Principal::Service {
            name: "github".to_owned(),
        },
        "merged PR",
    );
    service.seq = 4;

    let rows = ui_feed::build(&[owner, first_notice, second_notice, service], &[], clock);
    assert_eq!(rows.len(), 4);

    let owner_json = serde_json::to_string(&rows[0]).unwrap();
    assert!(owner_json.contains("\"type\":\"markdown\""));
    assert!(owner_json.contains("\"tooltip\":\"Copy\""));
    assert!(owner_json.contains("\"tooltip\":\"Forward\""));

    let UiNode::Collapsible { id: id1, .. } = unwrap_collapsible(&rows[1]) else {
        unreachable!();
    };
    let UiNode::Collapsible { id: id2, .. } = unwrap_collapsible(&rows[2]) else {
        unreachable!();
    };
    assert_eq!(id1, "feed-notice-2");
    assert_eq!(id2, "feed-notice-3");

    let service_json = serde_json::to_string(&rows[3]).unwrap();
    assert!(service_json.contains("\"name\":\"github\""));
    assert!(service_json.contains("\"value\":\"· merged PR\""));
    assert!(!service_json.contains("\"type\":\"collapsible\""));
}
