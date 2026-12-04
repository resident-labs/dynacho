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

fn unwrap_event_group(row: &UiNode) -> (&str, &str, &[UiNode]) {
    let UiNode::Collapsible {
        id,
        title,
        icon,
        tone,
        default_open,
        children,
        ..
    } = unwrap_collapsible(row)
    else {
        unreachable!();
    };
    assert_eq!(icon.as_deref(), Some("info"));
    assert_eq!(*tone, UiTone::Muted);
    assert!(!default_open);
    (id.as_str(), title.as_str(), children.as_slice())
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
    assert_eq!(*tone, UiTone::Muted);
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
async fn one_line_engine_notices_render_plain_rows_and_multiline_expand() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root = &created.root_session;
    host.set_selection(Some(room_id.as_str()), None);
    for (text, target) in [
        ("room notice", None),
        ("wake up", Some(&root.id)),
        ("Job j1 finished\noutput line", Some(&root.id)),
    ] {
        let body = json!({"room_id": room_id, "text": text, "target_session_id": target});
        let _ = link_call(&host, "post_notice", body).await.unwrap();
    }
    let rows = feed_rows(&host).await;
    let (group_row, _) = row_with(&rows, "room notice");
    let (group_id, _, group_children) = unwrap_event_group(&group_row);
    assert!(group_id.starts_with("feed-events-"));

    let (_, plain_json) = row_with(group_children, "room notice");
    assert!(!plain_json.contains("\"type\":\"collapsible\""));
    assert!(plain_json.contains("\"width\":14"));
    assert!(plain_json.contains("\"name\":\"info\""));
    assert!(plain_json.contains("\"value\":\"room notice\""));
    assert!(!plain_json.contains("\"tone\":\"default\""));
    assert!(!plain_json.contains('→'));
    assert!(!plain_json.contains("\"tooltip\":\"Copy\""));

    let (_, targeted_json) = row_with(group_children, "wake up");
    assert!(!targeted_json.contains("\"type\":\"collapsible\""));
    assert!(targeted_json.contains("\"name\":\"info\""));
    assert!(targeted_json.contains("\"value\":\"wake up\""));
    assert!(!targeted_json.contains("\"tone\":\"default\""));
    assert!(targeted_json.contains(&format!("\"value\":\"→ {}\"", root.name)));
    assert!(!targeted_json.contains("\"tooltip\":\"Copy\""));

    let (expanded_row, _) = row_with(group_children, "Job j1 finished");
    let expected_to = format!("→ {}", root.name);
    let expanded_id = assert_code_notice(
        &expanded_row,
        "Job j1 finished",
        Some(&expected_to),
        "Job j1 finished\noutput line",
    );
    assert!(expanded_id.starts_with("feed-notice-"));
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
    assert_eq!(rows.len(), 1);
    let UiNode::Box {
        style,
        children: run_rows,
    } = &rows[0]
    else {
        panic!("expected tight event-run wrapper");
    };
    assert_eq!(style.gap, Some(2));
    assert_eq!(run_rows.len(), 2);
    let pr = serde_json::to_string(&run_rows[0]).unwrap();
    assert!(pr.contains("\"name\":\"github\""));
    assert!(pr.contains("\"value\":\"github\""));
    assert!(pr.contains("\"value\":\"· PR opened: https://github.com/o/r/pull/1\""));
    assert!(!pr.contains("\"tone\":\"default\""));
    assert!(!pr.contains("\"type\":\"collapsible\""));
    assert!(!pr.contains("\"tooltip\":\"Copy\""));
    assert!(!pr.contains(&clock.stamp(NOW_MS)));
    let other = serde_json::to_string(&run_rows[1]).unwrap();
    assert!(other.contains("\"name\":\"info\""));
    assert!(other.contains("\"value\":\"checkins\""));
    assert!(!other.contains("\"tone\":\"default\""));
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
    let json = serde_json::to_string(&rows[0]).unwrap();
    assert!(!json.contains("\"type\":\"collapsible\""));
    assert!(json.contains("\"width\":14"));
    assert!(json.contains("\"name\":\"info\""));
    assert!(json.contains("\"value\":\"dyna3 paused\""));
    assert!(!json.contains('→'));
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
    entry.id = "evt-7".to_owned();

    let leading_blank = "\n\n  First non-empty line  \nsecond line";
    let mut blank_lead = event_entry(Principal::Engine, leading_blank);
    blank_lead.seq = 8;
    blank_lead.id = "evt-8".to_owned();

    let mut empty = event_entry(Principal::Engine, "   \n\t ");
    empty.seq = 9;
    empty.id = "evt-9".to_owned();

    let rows = ui_feed::build(&[entry, blank_lead, empty], &[], clock);
    assert_eq!(rows.len(), 1);
    let (group_id, group_title, children) = unwrap_event_group(&rows[0]);
    assert_eq!(group_id, "feed-events-evt-7");
    assert_eq!(group_title, "3 events · Engine notice");
    assert_eq!(children.len(), 3);
    assert_eq!(
        assert_code_notice(&children[0], &long_first, None, &body),
        "feed-notice-evt-7"
    );
    assert_eq!(
        assert_code_notice(&children[1], "First non-empty line", None, leading_blank),
        "feed-notice-evt-8"
    );
    let empty_json = serde_json::to_string(&children[2]).unwrap();
    assert!(!empty_json.contains("\"type\":\"collapsible\""));
    assert!(empty_json.contains("\"value\":\"Engine notice\""));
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
    entry.id = "evt-12".to_owned();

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
    assert_eq!(id, "feed-notice-evt-12");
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
    first_notice.id = "evt-2".to_owned();
    let mut second_notice = event_entry(Principal::Engine, "notice two\ndetail");
    second_notice.seq = 3;
    second_notice.id = "evt-3".to_owned();
    let mut service = event_entry(
        Principal::Service {
            name: "github".to_owned(),
        },
        "merged PR",
    );
    service.seq = 4;

    let rows = ui_feed::build(&[owner, first_notice, second_notice, service], &[], clock);
    assert_eq!(rows.len(), 2);

    let owner_json = serde_json::to_string(&rows[0]).unwrap();
    assert!(owner_json.contains("\"type\":\"markdown\""));
    assert!(owner_json.contains("\"tooltip\":\"Copy\""));
    assert!(owner_json.contains("\"tooltip\":\"Forward\""));

    let (group_id, group_title, children) = unwrap_event_group(&rows[1]);
    assert_eq!(group_id, "feed-events-evt-2");
    assert_eq!(group_title, "3 events · github · merged PR");
    assert_eq!(children.len(), 3);

    let UiNode::Collapsible { id: id1, .. } = unwrap_collapsible(&children[0]) else {
        unreachable!();
    };
    let UiNode::Collapsible { id: id2, .. } = unwrap_collapsible(&children[1]) else {
        unreachable!();
    };
    assert_eq!(id1, "feed-notice-evt-2");
    assert_eq!(id2, "feed-notice-evt-3");

    let service_json = serde_json::to_string(&children[2]).unwrap();
    assert!(service_json.contains("\"name\":\"github\""));
    assert!(service_json.contains("\"value\":\"· merged PR\""));
    assert!(!service_json.contains("\"type\":\"collapsible\""));
}

#[test]
fn separate_feeds_with_equal_seq_get_distinct_disclosure_ids() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let mut room_a = event_entry(Principal::Engine, "room a notice\ndetail a");
    room_a.seq = 5;
    room_a.id = "evt_room_a_5".to_owned();
    let mut room_b = event_entry(Principal::Engine, "room b notice\ndetail b");
    room_b.seq = 5;
    room_b.id = "evt_room_b_5".to_owned();

    let rows_a = ui_feed::build(&[room_a], &[], clock);
    let rows_b = ui_feed::build(&[room_b], &[], clock);

    let id_a = assert_code_notice(&rows_a[0], "room a notice", None, "room a notice\ndetail a");
    let id_b = assert_code_notice(&rows_b[0], "room b notice", None, "room b notice\ndetail b");
    assert_eq!(id_a, "feed-notice-evt_room_a_5");
    assert_eq!(id_b, "feed-notice-evt_room_b_5");
    assert_ne!(id_a, id_b);
}

#[test]
fn long_single_line_engine_notice_stays_plain_and_untruncated() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let long_line = format!(
        "Box started with {}",
        "a-very-long-unwrapped-detail-segment-".repeat(4)
    );
    let entry = event_entry(Principal::Engine, &long_line);
    let rows = ui_feed::build(&[entry], &[], clock);
    let json = serde_json::to_string(&rows[0]).unwrap();
    assert!(!json.contains("\"type\":\"collapsible\""));
    assert!(json.contains(&long_line));
    assert!(!json.contains('…'));
    assert!(!json.contains("\"overflow\":\"hidden\""));
}
