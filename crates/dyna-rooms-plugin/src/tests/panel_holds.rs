use std::sync::Arc;

use super::session_panel::{act, find, open_panel, page};
use super::*;

#[derive(Default)]
struct World {
    prs: Vec<Value>,
    issues: Vec<Value>,
    questions: Vec<Value>,
    pr_calls: usize,
}

fn held(items: &[Value], input: &Value) -> Vec<Value> {
    items
        .iter()
        .filter(|item| item["session_id"] == input["session_id"])
        .filter(|item| input["all"] == json!(true) || item["state"] == "open")
        .cloned()
        .collect()
}

fn answer(world: &Mutex<World>, service: &str, method: &str, input: &Value) -> Option<Value> {
    let mut world = world.lock().unwrap();
    match (service, method) {
        ("service.dyna_github", "pr_list") => {
            world.pr_calls += 1;
            Some(json!({ "prs": held(&world.prs, input) }))
        }
        ("service.dyna_github", "issue_list") => {
            Some(json!({ "issues": held(&world.issues, input) }))
        }
        ("service.dyna_ops", "question_list") => Some(json!({ "questions": world.questions })),
        _ => None,
    }
}

fn github_host(world: &Arc<Mutex<World>>) -> FakeHost {
    let world = Arc::clone(world);
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
            answer(&world, service, method, input).map(Ok)
        })),
        ..FakeHost::default()
    }
}

fn item(session_id: &str, number: i64, state: &str) -> Value {
    json!({
        "repo": "owner/repo",
        "number": number,
        "url": format!("https://github.com/owner/repo/pull/{number}"),
        "title": format!("Item {number}"),
        "state": state,
        "session_id": session_id,
    })
}

async fn lead_with_children(state: &RoomsState, host: &FakeHost, children: usize) -> String {
    let created = setup_room(state, host).await;
    let room_id = &created.room.id;
    let lead = start_child(state, host, room_id, "lead", &created.root_session.id).await;
    for idx in 0..children {
        let name = format!("worker-{idx}");
        let _ = start_child(state, host, room_id, &name, &lead.session.id).await;
    }
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    open_panel(host);
    lead.session.id
}

fn row_text(page: &Value, id: &str) -> (Value, Value) {
    let left = &find(page, "id", id).unwrap()["children"][0]["children"];
    (left[1]["value"].clone(), left[2]["value"].clone())
}

fn line(page: &Value, label: &str) -> Option<Value> {
    let id = format!("dyna.rooms.hold-item.{label}");
    find(page, "id", &id).map(|node| node["content"].clone())
}

#[tokio::test]
async fn two_open_prs_and_one_issue_give_rows_before_child_sessions() {
    let world = Arc::new(Mutex::new(World::default()));
    let host = github_host(&world);
    let state = RoomsState::new(RoomsConfig::default());
    let lead = lead_with_children(&state, &host, 3).await;
    {
        let mut world = world.lock().unwrap();
        world.prs = vec![item(&lead, 1, "open"), item(&lead, 2, "open")];
        world.issues = vec![item(&lead, 11, "open")];
    }
    let rendered = page(&state, &host).await;
    let text = rendered.to_string();
    let at = |id: &str| text.find(id).unwrap();
    assert!(at("dyna.rooms.holds.prs") < at("dyna.rooms.holds.issues"));
    assert!(at("dyna.rooms.holds.issues") < at("dyna.rooms.holds.child-sessions"));
    let prs = row_text(&rendered, "dyna.rooms.holds.prs");
    assert_eq!(prs, (json!("PRs"), json!("2")));
    let issues = row_text(&rendered, "dyna.rooms.holds.issues");
    assert_eq!(issues, (json!("Issue"), json!("1")));
    let children = row_text(&rendered, "dyna.rooms.holds.child-sessions");
    assert_eq!(children, (json!("Child sessions"), json!("3")));
}

#[tokio::test]
async fn a_modal_lists_open_items_as_links_and_leaves_out_merged_and_closed() {
    let world = Arc::new(Mutex::new(World::default()));
    let host = github_host(&world);
    let state = RoomsState::new(RoomsConfig::default());
    let lead = lead_with_children(&state, &host, 0).await;
    {
        let mut world = world.lock().unwrap();
        world.prs = vec![
            item(&lead, 1, "open"),
            item(&lead, 2, "open"),
            item(&lead, 3, "merged"),
            item("someone-else", 4, "open"),
        ];
        world.issues = vec![item(&lead, 11, "open"), item(&lead, 12, "closed")];
    }
    let _ = act(
        &state,
        &host,
        "rooms.open_hold_modal",
        json!({ "kind": "prs" }),
    )
    .await;
    let before = world.lock().unwrap().pr_calls;
    let rendered = page(&state, &host).await;
    assert_eq!(world.lock().unwrap().pr_calls, before + 1);
    assert_eq!(
        line(&rendered, "owner/repo#1"),
        Some(json!(
            "[owner/repo#1](https://github.com/owner/repo/pull/1)"
        ))
    );
    assert!(line(&rendered, "owner/repo#2").is_some());
    assert!(line(&rendered, "owner/repo#3").is_none());
    assert!(line(&rendered, "owner/repo#4").is_none());
    let text = rendered.to_string();
    assert!(!text.contains("Item 1"));
    assert!(!text.contains("rooms.open_url"));
    let _ = act(
        &state,
        &host,
        "rooms.open_hold_modal",
        json!({ "kind": "issues" }),
    )
    .await;
    let rendered = page(&state, &host).await;
    assert!(line(&rendered, "owner/repo#11").is_some());
    assert!(line(&rendered, "owner/repo#12").is_none());
}

#[tokio::test]
async fn a_kind_with_nothing_open_has_no_row() {
    let world = Arc::new(Mutex::new(World::default()));
    let host = github_host(&world);
    let state = RoomsState::new(RoomsConfig::default());
    let lead = lead_with_children(&state, &host, 0).await;
    world.lock().unwrap().issues = vec![item(&lead, 11, "open")];
    world.lock().unwrap().prs = vec![item(&lead, 3, "merged")];
    let text = page(&state, &host).await.to_string();
    assert!(!text.contains("dyna.rooms.holds.prs"));
    assert!(text.contains("dyna.rooms.holds.issues"));
    assert!(text.contains("dyna.rooms.holds.child-sessions"));
}

#[tokio::test]
async fn a_blocked_question_marks_each_line_until_it_is_answered() {
    let world = Arc::new(Mutex::new(World::default()));
    let host = github_host(&world);
    let state = RoomsState::new(RoomsConfig::default());
    let lead = lead_with_children(&state, &host, 0).await;
    {
        let mut world = world.lock().unwrap();
        world.prs = vec![item(&lead, 1, "open"), item(&lead, 2, "open")];
        world.questions = vec![
            json!({ "session_id": &lead, "blocked": true, "state": "pending" }),
            json!({ "session_id": "someone-else", "blocked": true, "state": "pending" }),
        ];
    }
    let _ = act(
        &state,
        &host,
        "rooms.open_hold_modal",
        json!({ "kind": "prs" }),
    )
    .await;
    let blocked = |text: String| text.matches("\"label\":\"Blocked\"").count();
    assert_eq!(blocked(page(&state, &host).await.to_string()), 3);
    world.lock().unwrap().questions[0]["state"] = json!("answered");
    assert_eq!(blocked(page(&state, &host).await.to_string()), 0);
}

#[tokio::test]
async fn closing_the_panel_closes_its_hold_modal() {
    let world = Arc::new(Mutex::new(World::default()));
    let host = github_host(&world);
    let state = RoomsState::new(RoomsConfig::default());
    let lead = lead_with_children(&state, &host, 0).await;
    world.lock().unwrap().prs = vec![item(&lead, 1, "open")];
    let _ = act(
        &state,
        &host,
        "rooms.open_hold_modal",
        json!({ "kind": "prs" }),
    )
    .await;
    assert!(
        page(&state, &host)
            .await
            .to_string()
            .contains("dyna.rooms.hold-modal")
    );
    let res = act(&state, &host, "rooms.toggle_panel", Value::Null).await;
    assert!(res.ok, "{:?}", res.message);
    let text = page(&state, &host).await.to_string();
    assert!(!text.contains("dyna.rooms.hold-modal"));
    assert!(!text.contains("dyna.rooms.panel-scroll"));
}

#[tokio::test]
async fn a_blocked_row_is_as_tall_as_one_without_a_pill() {
    let world = Arc::new(Mutex::new(World::default()));
    let host = github_host(&world);
    let state = RoomsState::new(RoomsConfig::default());
    let lead = lead_with_children(&state, &host, 1).await;
    {
        let mut world = world.lock().unwrap();
        world.prs = vec![item(&lead, 1, "open")];
        world.questions = vec![json!({ "session_id": &lead, "blocked": true, "state": "pending" })];
    }
    let rendered = page(&state, &host).await;
    let style = |id: &str| find(&rendered, "id", id).unwrap()["style"].clone();
    let blocked = style("dyna.rooms.holds.prs");
    let plain = style("dyna.rooms.holds.child-sessions");
    assert!(rendered.to_string().contains("\"label\":\"Blocked\""));
    assert!(blocked["height"].is_u64());
    assert_eq!(blocked["height"], plain["height"]);
    assert!(blocked["padding_y"].is_null());
}
