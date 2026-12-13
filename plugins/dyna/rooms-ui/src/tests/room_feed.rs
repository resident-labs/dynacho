use super::*;

use dyna_room::api::FeedEntry;
use dyna_room::time::Clock;
use dyna_room::types::{Conversation, PostCreated};
use nacho_contracts::ui::{SurfaceBg, UiNode};

use super::feed_tail::feed_rows;
use crate::ui_feed;
use crate::ui_identity::{hue, initials};

pub(super) const NOW_MS: i64 = 1_700_000_000_000;

async fn session_post(host: &FakeHost, from: &str, text: &str) {
    let res = tool_call(host, from, "post", json!({ "text": text })).await;
    assert!(res.ok, "{}", res.output);
}

pub(super) fn owner_entry(seq: u64, at_ms: i64, mentions: Vec<Principal>) -> FeedEntry {
    FeedEntry {
        id: format!("entry-{seq}"),
        seq,
        from: Principal::Owner,
        surface: Surface::Feed,
        post: PostCreated {
            text: format!("post {seq}"),
            home: Conversation::Feed,
            mentions,
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: at_ms,
        deliveries: Vec::new(),
        end_turn: false,
        notice_kind: None,
        host_exported_paths: false,
        attachments: Vec::new(),
    }
}

pub(super) fn row_with(rows: &[UiNode], text: &str) -> (UiNode, String) {
    rows.iter()
        .map(|row| (row.clone(), serde_json::to_string(row).unwrap()))
        .find(|(_, json)| json.contains(text))
        .unwrap_or_else(|| panic!("no row holds {text}"))
}

#[tokio::test]
async fn an_owner_post_is_a_row_named_you_with_the_accent_tile() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    let body = json!({"room_id": room_id, "text": "hi from aria"});
    let _ = owner_call(&host, "owner_post", body).await.unwrap();
    let (_, json) = row_with(&feed_rows(&host).await, "hi from aria");
    let accent = serde_json::to_string(&SurfaceBg::Accent).unwrap();
    let bubble = serde_json::to_string(&SurfaceBg::UserBubble).unwrap();
    assert!(json.contains("\"value\":\"you\""));
    assert!(json.contains(&format!("\"bg\":{accent}")));
    assert!(json.contains("\"name\":\"user\""));
    assert!(!json.contains(&bubble));
    assert!(json.contains("\"type\":\"markdown\""));
}

#[tokio::test]
async fn consecutive_root_posts_are_one_run_with_one_name_line() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root = &created.root_session;
    let lead = start_child(&host, room_id, "planner-two", &root.id).await;
    host.set_selection(Some(room_id.as_str()), None);
    session_post(&host, &root.id, "first **point**").await;
    session_post(&host, &root.id, "second point").await;
    session_post(&host, &lead.session.id, "from the lead").await;
    let rows = feed_rows(&host).await;

    let (_, run) = row_with(&rows, "first **point**");
    assert!(run.contains("second point"));
    assert!(!run.contains("from the lead"));
    assert_eq!(run.matches("\"type\":\"markdown\"").count(), 2);
    assert_eq!(
        run.matches(&format!("\"value\":\"{}\"", root.name)).count(),
        1
    );
    assert_eq!(run.matches("\"name\":\"box\"").count(), 1);
    assert_eq!(run.matches("\"tooltip\":\"Copy\"").count(), 2);

    let (_, other) = row_with(&rows, "from the lead");
    assert!(other.contains("\"value\":\"planner-two\""));
    assert!(other.contains("\"value\":\"PT\""));
}

#[tokio::test]
async fn a_post_with_mentions_names_its_recipients() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let _ = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), None);
    let body = json!({"room_id": room_id, "text": "both of you", "mentions": ["lead", "root"]});
    let _ = owner_call(&host, "owner_post", body).await.unwrap();
    let (_, json) = row_with(&feed_rows(&host).await, "both of you");
    assert!(json.contains("→ lead, root"));
}

#[tokio::test]
async fn a_long_recipient_list_ends_with_an_ellipsis() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let mut names = Vec::new();
    for idx in 0..6 {
        let name = format!("reviewer-with-a-long-name-{idx}");
        let _ = start_child(&host, room_id, &name, &created.root_session.id).await;
        names.push(name);
    }
    host.set_selection(Some(room_id.as_str()), None);
    let body = json!({"room_id": room_id, "text": "all of you", "mentions": names});
    let _ = owner_call(&host, "owner_post", body).await.unwrap();
    let (_, json) = row_with(&feed_rows(&host).await, "all of you");
    assert!(json.contains("\"→ reviewer-with-a-long-name-0, "));
    assert!(json.contains("…\""));
    assert!(!json.contains("reviewer-with-a-long-name-5"));
}

#[test]
fn a_run_breaks_on_new_recipients_or_a_new_local_day() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: -360,
    };
    let lead = vec![Principal::session("lead")];
    let ci = vec![Principal::session("ci")];
    let same = [
        owner_entry(1, NOW_MS, lead.clone()),
        owner_entry(2, NOW_MS + 3_600_000, lead.clone()),
    ];
    assert_eq!(ui_feed::build(&same, &[], clock).len(), 1);
    let retargeted = [
        owner_entry(1, NOW_MS, lead.clone()),
        owner_entry(2, NOW_MS, ci),
    ];
    let rows = ui_feed::build(&retargeted, &[], clock);
    assert_eq!(rows.len(), 2);
    let second = serde_json::to_string(&rows[1]).unwrap();
    assert!(second.contains("post 2") && second.contains("\"value\":\"you\""));
    let midnight = 1_700_028_000_000;
    let night = [
        owner_entry(1, midnight - 60_000, lead.clone()),
        owner_entry(2, midnight + 60_000, lead),
    ];
    assert_eq!(ui_feed::build(&night, &[], clock).len(), 2);
}

#[tokio::test]
async fn the_time_is_in_the_owner_zone() {
    let host = FakeHost::default();
    *host.owner_offset.lock().unwrap() = -360;
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    session_post(&host, &created.root_session.id, "on time").await;
    let feed = rooms::read_feed(&host, room_id, 0, None).await.unwrap();
    let at = feed.iter().find(|e| e.post.text == "on time").unwrap().created_at_ms;
    let owner = Clock {
        now_ms: host.now_ms(),
        offset_minutes: -360,
    };
    let utc = Clock {
        offset_minutes: 0,
        ..owner
    };
    let (_, json) = row_with(&feed_rows(&host).await, "on time");
    assert!(json.contains(&format!("\"value\":\"{}\"", owner.stamp(at))));
    assert!(!json.contains(&format!("\"value\":\"{}\"", utc.stamp(at))));
}

#[test]
fn the_time_string_follows_dyna() {
    let utc = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let owner = Clock {
        offset_minutes: -360,
        ..utc
    };
    assert_eq!(utc.stamp(NOW_MS), "10:13 PM");
    assert_eq!(owner.stamp(NOW_MS), "4:13 PM");
    assert_eq!(utc.stamp(NOW_MS - 86_400_000), "Nov 13, 10:13 PM");
    assert_eq!(utc.stamp(1_767_225_900_000), "Jan 1, 12:05 AM");
    assert_eq!(utc.stamp(1_709_208_000_000), "Feb 29, 12:00 PM");
    let evening = Clock {
        now_ms: 1_700_013_600_000,
        offset_minutes: -360,
    };
    let evening_utc = Clock {
        offset_minutes: 0,
        ..evening
    };
    assert_eq!(evening.stamp(NOW_MS), "4:13 PM");
    assert_eq!(evening_utc.stamp(NOW_MS), "Nov 14, 10:13 PM");
}

#[test]
fn hue_and_initials_match_dyna() {
    assert_eq!(hue("dynacho-lead"), 90);
    assert_eq!(hue("root"), 75);
    assert_eq!(initials("dynacho-lead"), "DL");
    assert_eq!(initials("root"), "RO");
}

#[tokio::test]
async fn a_long_post_is_not_cut() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    host.set_selection(Some(room_id.as_str()), None);
    let text = "é".repeat(2000);
    session_post(&host, &created.root_session.id, &text).await;
    let (_, json) = row_with(&feed_rows(&host).await, &"é".repeat(100));
    assert!(json.contains(&text));
    assert!(!json.contains('…'));
}

#[tokio::test]
async fn dm_posts_do_not_appear_in_the_room_feed() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    host.set_selection(Some(room_id.as_str()), None);
    let feed_body = json!({"room_id": room_id, "text": "visible in feed"});
    let _ = owner_call(&host, "owner_post", feed_body).await.unwrap();
    let dm_body = json!({"room_id": room_id, "session_id": root_id, "text": "private dm note"});
    let _ = owner_call(&host, "owner_dm", dm_body).await.unwrap();
    let rows = feed_rows(&host).await;
    let all = serde_json::to_string(&rows).unwrap();
    assert!(all.contains("visible in feed"));
    assert!(!all.contains("private dm note"));
}

#[test]
fn build_filters_dm_surface_and_dm_home_replies_without_splitting_feed_runs() {
    let clock = Clock {
        now_ms: NOW_MS,
        offset_minutes: 0,
    };
    let first = owner_entry(1, NOW_MS, Vec::new());
    let mut dm = owner_entry(2, NOW_MS, vec![Principal::session("root")]);
    dm.surface = Surface::Dm;
    dm.post.home = Conversation::Dm {
        session: "root".to_owned(),
    };
    dm.post.text = "secret dm".to_owned();
    let mut dm_reply = owner_entry(3, NOW_MS, vec![Principal::Owner]);
    dm_reply.from = Principal::session("root");
    dm_reply.surface = Surface::Session;
    dm_reply.post.home = Conversation::Dm {
        session: "root".to_owned(),
    };
    dm_reply.post.text = "secret dm reply".to_owned();
    let second = owner_entry(4, NOW_MS, Vec::new());
    let rows = ui_feed::build(&[first, dm, dm_reply, second], &[], clock);
    assert_eq!(rows.len(), 1);
    let json = serde_json::to_string(&rows[0]).unwrap();
    assert!(json.contains("post 1") && json.contains("post 4"));
    assert!(!json.contains("secret dm"));
}

#[tokio::test]
async fn a_dm_burst_does_not_crowd_out_earlier_feed_posts() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    host.set_selection(Some(room_id.as_str()), None);
    let feed_body = json!({"room_id": room_id, "text": "keep this feed post"});
    let _ = owner_call(&host, "owner_post", feed_body).await.unwrap();
    for idx in 0..110 {
        let dm_body = json!({
            "room_id": room_id,
            "session_id": root_id,
            "text": format!("burst dm {idx}"),
        });
        let _ = owner_call(&host, "owner_dm", dm_body).await.unwrap();
    }
    let rows = feed_rows(&host).await;
    let all = serde_json::to_string(&rows).unwrap();
    assert!(all.contains("keep this feed post"));
    assert!(!all.contains("burst dm"));
}
