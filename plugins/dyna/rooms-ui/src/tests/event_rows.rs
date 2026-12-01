use super::*;

use dyna_room::api::FeedEntry;
use dyna_room::time::Clock;
use nacho_contracts::ui::PositionSpec;

use super::feed_tail::feed_rows;
use super::room_feed::{NOW_MS, owner_entry, row_with};
use crate::ui_feed;

fn event_entry(from: Principal, text: &str) -> FeedEntry {
    let mut entry = owner_entry(1, NOW_MS, Vec::new());
    entry.from = from;
    entry.post.text = text.to_owned();
    entry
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
async fn an_engine_notice_is_an_event_row_naming_its_target() {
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
    let (_, plain) = row_with(&rows, "room notice");
    assert!(plain.contains("\"name\":\"info\""));
    assert!(plain.contains("\"value\":\"room notice\""));
    assert!(!plain.contains("\"weight\":\"medium\""));
    assert!(!plain.contains("\"tooltip\":\"Copy\""));
    let (_, targeted) = row_with(&rows, "wake up");
    assert!(targeted.contains(&format!("\"value\":\"→ {}\"", root.name)));
    assert!(targeted.contains("\"weight\":\"medium\""));
    assert!(targeted.contains("\"value\":\"· wake up\""));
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
    assert!(!pr.contains("\"tooltip\":\"Copy\""));
    assert!(!pr.contains(&clock.stamp(NOW_MS)));
    let other = serde_json::to_string(&rows[1]).unwrap();
    assert!(other.contains("\"name\":\"info\""));
    assert!(other.contains("\"value\":\"checkins\""));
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
    assert!(json.contains("\"name\":\"info\""));
    assert!(json.contains("\"value\":\"dyna3 paused\""));
    assert!(!json.contains('→'));
    assert!(!json.contains("\"weight\":\"medium\""));
}
