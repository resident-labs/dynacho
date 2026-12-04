use super::*;

use super::rail::{act, render};
use super::settings_rooms::find;

fn open_room(host: &FakeHost, room_id: &str) {
    *host.rooms.lock().unwrap() = Some(json!([
        { "id": "r1", "name": "dyna", "paused": false, "approval_required": true },
        { "id": "r2", "name": "work", "paused": false },
    ]));
    act(host, "ui.set_settings_tab", json!({ "tab": "rooms" }));
    act(host, "ui.open_room_settings", json!({ "room_id": room_id }));
}

fn settings(host: &FakeHost) -> Value {
    serde_json::to_value(render(host, crate::shell::SLOT_SETTINGS)).unwrap()
}

fn dispatch_action(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    decode(block_on(api::dispatch(host, meta, action_req(action_id, payload))).unwrap()).unwrap()
}

fn github_calls(host: &FakeHost, method: &str) -> Vec<Value> {
    let expected = format!("{}.{method}", crate::manifest::GITHUB_SERVICE);
    host.owner_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| *name == expected)
        .map(|(_, input)| input.clone())
        .collect()
}

#[test]
fn open_room_shows_empty_repositories_state_and_add_control() {
    let host = FakeHost::default();
    open_room(&host, "r1");
    let tree = settings(&host);
    assert!(find(&tree, "value", "Repositories").is_some());
    assert!(find(&tree, "value", "owner/name").is_none());
    assert_eq!(
        find(
            &tree,
            "value",
            "Sessions check out these repositories. Turn on PR events to watch pull request updates for this room."
        )
        .unwrap()["tone"],
        "muted"
    );
    assert_eq!(
        find(&tree, "value", "No repositories linked to this room yet.").unwrap()["tone"],
        "muted"
    );
    let input = find(&tree, "field_id", "dyna.ui.settings.room-repo.r1.0").unwrap();
    assert_eq!(input["placeholder"], "owner/name");
    assert_eq!(input["submit_action"], Value::Null);
    let add = find(&tree, "id", "dyna.ui.settings.room-repo-add.r1").unwrap();
    assert_eq!(add["action_id"], "ui.add_room_repo");
    assert_eq!(add["payload"], json!({ "room_id": "r1" }));
    assert_eq!(add["field_ids"], json!(["dyna.ui.settings.room-repo.r1.0"]));
}

#[test]
fn adding_and_toggling_repositories_calls_github_service() {
    let host = FakeHost::default();
    open_room(&host, "r1");
    host.events.lock().unwrap().clear();

    act(
        &host,
        "ui.add_room_repo",
        json!({
            "room_id": "r1",
            "fields": { "dyna.ui.settings.room-repo.r1.0": " resident-labs/dynacho " }
        }),
    );
    assert_eq!(
        github_calls(&host, "register_repo"),
        vec![json!({ "room_id": "r1", "repo": "resident-labs/dynacho" })]
    );
    assert!(host.events.lock().unwrap().is_empty());

    let tree = settings(&host);
    assert!(find(&tree, "value", "resident-labs/dynacho").is_some());
    assert!(find(&tree, "field_id", "dyna.ui.settings.room-repo.r1.1").is_some());
    let toggle_id = "dyna.ui.settings.room-repo-pr.r1.resident-labs/dynacho";
    let toggle = find(&tree, "id", toggle_id).unwrap();
    assert_eq!(toggle["checked"], false);
    assert_eq!(toggle["action_id"], "ui.set_room_repo_pr_events");

    act(
        &host,
        "ui.set_room_repo_pr_events",
        json!({
            "room_id": "r1",
            "repo": "resident-labs/dynacho",
            "checked": true,
        }),
    );
    assert_eq!(
        github_calls(&host, "set_repo_pr_events"),
        vec![json!({
            "room_id": "r1",
            "repo": "resident-labs/dynacho",
            "pr_events": true,
        })]
    );
    assert_eq!(find(&settings(&host), "id", toggle_id).unwrap()["checked"], true);
}

#[test]
fn removing_repository_clears_list_and_stale_toggle_fails() {
    let host = FakeHost::default();
    open_room(&host, "r1");
    act(
        &host,
        "ui.add_room_repo",
        json!({
            "room_id": "r1",
            "fields": { "dyna.ui.settings.room-repo.r1.0": "resident-labs/dynacho" }
        }),
    );
    act(
        &host,
        "ui.remove_room_repo",
        json!({ "room_id": "r1", "repo": "resident-labs/dynacho" }),
    );
    assert_eq!(
        github_calls(&host, "unregister_repo"),
        vec![json!({ "room_id": "r1", "repo": "resident-labs/dynacho" })]
    );
    let tree = settings(&host);
    assert!(find(&tree, "value", "resident-labs/dynacho").is_none());
    assert!(find(&tree, "value", "No repositories linked to this room yet.").is_some());

    let stale_toggle = dispatch_action(
        &host,
        "ui.set_room_repo_pr_events",
        json!({
            "room_id": "r1",
            "repo": "resident-labs/dynacho",
            "checked": true,
        }),
    );
    assert!(!stale_toggle.ok);
    assert!(host.repos.lock().unwrap().is_empty());
}

#[test]
fn add_requires_explicit_room_id_without_text_or_selection_fallback() {
    let host = FakeHost::default();
    open_room(&host, "r2");
    let res = dispatch_action(
        &host,
        "ui.add_room_repo",
        json!({ "text": "resident-labs/nacho", "value": "resident-labs/nacho" }),
    );
    assert!(!res.ok);
    assert!(github_calls(&host, "register_repo").is_empty());
}

#[test]
fn invalid_repo_and_service_failures_render_danger_states() {
    let host = FakeHost::default();
    open_room(&host, "r1");

    let res = dispatch_action(
        &host,
        "ui.add_room_repo",
        json!({ "room_id": "r1", "fields": { "dyna.ui.settings.room-repo.r1.0": "bad-repo" } }),
    );
    assert!(!res.ok);
    assert!(github_calls(&host, "register_repo").is_empty());
    let tree = settings(&host);
    assert_eq!(
        find(&tree, "value", crate::repos::REPO_PATTERN_PROBLEM).unwrap()["tone"],
        "danger"
    );

    host.failing.lock().unwrap().insert(
        "register_repo".to_owned(),
        "repository resident-labs/dynacho is already registered to room r2".to_owned(),
    );
    let res = dispatch_action(
        &host,
        "ui.add_room_repo",
        json!({
            "room_id": "r1",
            "fields": { "dyna.ui.settings.room-repo.r1.0": "resident-labs/dynacho" }
        }),
    );
    assert!(!res.ok);
    let tree = settings(&host);
    assert_eq!(
        find(
            &tree,
            "value",
            "repository resident-labs/dynacho is already registered to room r2"
        )
        .unwrap()["tone"],
        "danger"
    );

    act(&host, "ui.open_room_settings", json!({ "room_id": "r2" }));
    host.failing
        .lock()
        .unwrap()
        .insert("list_repos".to_owned(), "github unavailable".to_owned());
    let tree = settings(&host);
    assert_eq!(
        find(&tree, "value", "Couldn't load repositories: github unavailable").unwrap()["tone"],
        "danger"
    );
}
