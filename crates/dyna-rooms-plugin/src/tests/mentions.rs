use super::*;

use crate::mentions::parse_mentions;
use crate::models::SessionRecord;
use nacho_contracts::ui::UiActionRes;

fn session(name: &str, parent: Option<&str>, state: &str) -> SessionRecord {
    decode(json!({
        "id": format!("ses_{name}"),
        "room_id": "room_1",
        "name": name,
        "parent": parent,
        "state": state,
    }))
    .unwrap()
}

fn room() -> Vec<SessionRecord> {
    vec![
        session("root", None, "open"),
        session("lead", Some("ses_root"), "open"),
        session("runner2", Some("ses_lead"), "open"),
        session("gone", Some("ses_root"), "closed"),
        session("parent", Some("ses_root"), "open"),
        session("children", Some("ses_root"), "open"),
        session("siblings", Some("ses_root"), "open"),
    ]
}

fn mentions(draft: &str) -> Vec<String> {
    parse_mentions(draft, &room()).mentions
}

#[test]
fn a_name_at_the_start_or_after_space_tab_newline_or_paren_is_a_mention() {
    assert_eq!(mentions("@runner2 go"), ["runner2"]);
    assert_eq!(mentions("ask @lead now"), ["lead"]);
    assert_eq!(mentions("ask\t@lead"), ["lead"]);
    assert_eq!(mentions("first\n@lead"), ["lead"]);
    assert_eq!(mentions("(cc @lead)"), ["lead"]);
    assert_eq!(mentions("(@lead)"), ["lead"]);
}

#[test]
fn a_mention_may_end_in_punctuation() {
    assert_eq!(mentions("@lead, look"), ["lead"]);
    assert_eq!(mentions("thanks @runner2!"), ["runner2"]);
    assert_eq!(mentions("is it @lead?"), ["lead"]);
}

#[test]
fn a_name_in_code_after_a_letter_or_of_no_open_session_stays_text() {
    assert!(mentions("run `@lead` here").is_empty());
    assert!(mentions("``a ` @lead``").is_empty());
    assert!(mentions("mail me@lead").is_empty());
    assert!(mentions("@gone are you there").is_empty());
    assert!(mentions("@nobody").is_empty());
}

#[test]
fn an_escaped_at_is_sent_as_plain_text() {
    let parsed = parse_mentions(r"say \@lead", &room());
    assert!(parsed.mentions.is_empty());
    assert_eq!(parsed.text, "say @lead");
    let coded = parse_mentions(r"`\@lead`", &room());
    assert_eq!(coded.text, r"`\@lead`");
}

#[test]
fn each_name_counts_once_and_the_text_is_sent_as_typed() {
    let parsed = parse_mentions("  @lead and @runner2, then @lead again  ", &room());
    assert_eq!(parsed.mentions, ["lead", "runner2"]);
    assert_eq!(parsed.text, "@lead and @runner2, then @lead again");
}

#[test]
fn group_names_and_a_non_root_root_are_not_mentionable() {
    assert!(mentions("@parent @children @siblings").is_empty());
    assert_eq!(mentions("@root"), ["root"]);
    let other = vec![session("root", Some("ses_lead"), "open")];
    assert!(parse_mentions("@root", &other).mentions.is_empty());
}

#[tokio::test]
async fn the_feed_composer_delivers_to_the_session_it_names() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let runner = start_child(&state, &host, room_id, "runner2", &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &runner.session.id, "turn_1").await;
    host.set_selection(Some(room_id.as_str()), None);
    let req = json!({
        "surface_id": "dyna.rooms.composer",
        "plugin_id": "dyna.rooms",
        "service": "service.dyna_rooms",
        "action_id": "rooms.post_text",
        "payload": { "text": "@runner2 room steer" },
    });
    let res: UiActionRes =
        decode(owner_call(&state, &host, "ui_action", req).await.unwrap()).unwrap();
    assert!(res.ok, "{:?}", res.message);
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let post = feed
        .iter()
        .find(|e| e.post.text == "@runner2 room steer")
        .unwrap();
    assert_eq!(
        post.post.mentions,
        vec![Principal::session(runner.session.id.clone())]
    );
    let to: Vec<_> = post
        .deliveries
        .iter()
        .filter_map(|d| d.to.session_id())
        .collect();
    assert_eq!(to, [runner.session.id.as_str()]);
}
