use nacho_contracts::ui::{SuggestGroup, Suggestion};

use super::*;

fn listing_host(commands: Value) -> FakeHost {
    FakeHost {
        services: Some(Box::new(move |service, method, _| {
            if (service, method) != (services::COMMANDS, "list") {
                return None;
            }
            Some(Ok(json!({ "commands": commands.clone() })))
        })),
        ..FakeHost::default()
    }
}

fn composer_suggest(node: &Value) -> Option<Vec<SuggestGroup>> {
    if node["type"] == "composer" {
        return Some(decode(node["suggest"].clone()).unwrap());
    }
    let children = node.as_object()?.values();
    children
        .flat_map(|value| match value {
            Value::Array(items) => items.clone(),
            other => vec![other.clone()],
        })
        .find_map(|child| composer_suggest(&child))
}

async fn rendered_suggest(host: &FakeHost, slot: &str) -> Vec<SuggestGroup> {
    let surface = owner_call(host, "render_ui", json!({ "slot": slot }))
        .await
        .unwrap();
    composer_suggest(&surface).expect("no composer on the surface")
}

fn pause_and_swarm() -> Vec<SuggestGroup> {
    vec![SuggestGroup {
        trigger: '/',
        items: vec![
            Suggestion {
                label: "pause".to_owned(),
                detail: Some("Pause this room".to_owned()),
                insert: "/pause ".to_owned(),
            },
            Suggestion {
                label: "swarm".to_owned(),
                detail: None,
                insert: "/swarm ".to_owned(),
            },
        ],
    }]
}

fn two_commands() -> Value {
    json!([
        { "name": "pause", "description": "Pause this room" },
        { "name": "swarm", "description": "" },
    ])
}

#[tokio::test]
async fn the_room_composer_offers_each_listed_command_after_a_slash() {
    let host = listing_host(two_commands());
    let created = setup_room(&host).await;
    host.set_selection(Some(created.room.id.as_str()), None);
    let suggest = rendered_suggest(&host, "dyna_rooms_main").await;
    assert_eq!(suggest, pause_and_swarm());
}

#[tokio::test]
async fn the_session_composer_offers_no_commands_since_a_dm_runs_none() {
    let host = listing_host(two_commands());
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let lead = start_child(&host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    let suggest = rendered_suggest(&host, "dyna_rooms_session").await;
    assert!(suggest.is_empty());
}

#[tokio::test]
async fn no_commands_or_a_failing_host_leaves_the_suggestions_empty() {
    for host in [listing_host(json!([])), FakeHost::default()] {
        let created = setup_room(&host).await;
        host.set_selection(Some(created.room.id.as_str()), None);
        assert!(rendered_suggest(&host, "dyna_rooms_main").await.is_empty());
    }
}
