use super::*;

use super::session_chat::{event, page};

struct Ids {
    lead: String,
    root: String,
    ci: String,
}

async fn lead_page(events: impl FnOnce(&Ids) -> Vec<Value>) -> String {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    let lead = start_child(&state, &host, room_id, "rooms-lead", root_id).await;
    let ci = start_child(&state, &host, room_id, "ci-lead", root_id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let ids = Ids {
        lead: lead.session.id.clone(),
        root: root_id.clone(),
        ci: ci.session.id,
    };
    *host.session_events.lock().unwrap() = events(&ids);
    page(&state, &host).await
}

fn post_call(seq: u64, sid: &str, text: &str, mentions: &[&str]) -> Value {
    let arguments = json!({ "text": text, "mentions": mentions });
    let payload = json!({ "call_id": format!("p{seq}"), "name": "post", "arguments": arguments });
    event(seq, sid, "tool_call", payload)
}

fn post_result(seq: u64, sid: &str, call_seq: u64, result: Value) -> Value {
    let payload = json!({ "call_id": format!("p{call_seq}"), "result": result });
    event(seq, sid, "tool_result", payload)
}

fn sent_to(ids: &[&str]) -> Value {
    let output = json!({ "event_id": "e", "seq": 1, "delivered_to": ids }).to_string();
    json!({ "ok": true, "summary": "post sent", "output": output })
}

#[tokio::test]
async fn a_post_with_two_mentions_shows_where_it_went_over_a_muted_markdown_body() {
    let rendered = lead_page(|ids| {
        let sid = ids.lead.as_str();
        let text = "Status:\n\n- panel: done\n- feed: merged";
        vec![
            event(1, sid, "user_message", json!({ "content": "report" })),
            post_call(2, sid, text, &["@parent", "ci-lead"]),
            post_result(3, sid, 2, sent_to(&[&ids.root, &ids.ci])),
        ]
    })
    .await;
    assert!(rendered.contains("\"→ root, ci-lead in #dyna\""));
    assert!(rendered.contains("- panel: done\\n- feed: merged"));
    assert!(rendered.contains("\"opacity\":60"));
    assert!(!rendered.contains("\"title\":\"post\""));
    assert!(!rendered.contains("Not sent"));
}

#[tokio::test]
async fn a_post_with_no_mentions_names_the_room() {
    let rendered = lead_page(|ids| {
        let sid = ids.lead.as_str();
        vec![
            event(1, sid, "user_message", json!({ "content": "report" })),
            post_call(2, sid, "All green.", &[]),
            post_result(3, sid, 2, sent_to(&[])),
        ]
    })
    .await;
    assert!(rendered.contains("\"→ #dyna\""));
    assert!(rendered.contains("All green."));
}

#[tokio::test]
async fn a_sent_post_that_reached_nobody_says_no_one() {
    let rendered = lead_page(|ids| {
        let sid = ids.lead.as_str();
        vec![
            event(1, sid, "user_message", json!({ "content": "report" })),
            post_call(2, sid, "Anyone?", &["rooms-lead"]),
            post_result(3, sid, 2, sent_to(&[])),
        ]
    })
    .await;
    assert!(rendered.contains("\"→ no one\""));
    assert!(!rendered.contains("in #dyna"));
    assert!(rendered.contains("Anyone?"));
}

#[tokio::test]
async fn a_sent_post_names_who_it_reached_not_what_was_typed() {
    let rendered = lead_page(|ids| {
        let sid = ids.lead.as_str();
        vec![
            event(1, sid, "user_message", json!({ "content": "report" })),
            post_call(2, sid, "Heads up.", &["@siblings"]),
            post_result(3, sid, 2, sent_to(&[&ids.ci])),
        ]
    })
    .await;
    assert!(rendered.contains("\"→ ci-lead in #dyna\""));
    assert!(!rendered.contains("siblings"));
}

#[tokio::test]
async fn a_failed_post_keeps_its_row_and_shows_the_error() {
    let failed = json!({ "ok": false, "summary": "error [invalid_address]", "output": "invalid mention 'no one'" });
    let rendered = lead_page(|ids| {
        let sid = ids.lead.as_str();
        vec![
            event(1, sid, "user_message", json!({ "content": "report" })),
            post_call(2, sid, "Hello?", &["no one"]),
            post_result(3, sid, 2, failed),
        ]
    })
    .await;
    assert!(rendered.contains("\"→ no one in #dyna\""));
    assert!(rendered.contains("Hello?"));
    assert!(rendered.contains("Not sent: invalid mention 'no one'"));
    assert!(rendered.contains("\"tone\":\"danger\""));
}

#[tokio::test]
async fn a_post_being_sent_shows_the_same_row_and_other_tools_keep_theirs() {
    let rendered = lead_page(|ids| {
        let sid = ids.lead.as_str();
        let run = json!({ "call_id": "c1", "name": "run_command", "arguments": { "command": "cargo test" } });
        vec![
            event(1, sid, "user_message", json!({ "content": "report" })),
            event(2, sid, "tool_call", run),
            post_call(3, sid, "Tests are running.", &["ci-lead"]),
        ]
    })
    .await;
    assert!(rendered.contains("\"→ ci-lead in #dyna\""));
    assert!(rendered.contains("Tests are running."));
    assert!(rendered.contains("cargo test"));
    assert_eq!(rendered.matches("\"type\":\"collapsible\"").count(), 1);
}
