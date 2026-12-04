use super::*;

use super::rail::{act, last_view, render};
use super::settings_rooms::find;
use crate::new_room::name_problem;
use crate::rooms::RoomView;

const PATTERN: &str =
    "Use 1 to 64 letters, digits, dots, underscores or hyphens, starting with a letter or digit.";

fn modal(host: &FakeHost) -> Option<Value> {
    let tree = serde_json::to_value(render(host, "left_rail")).unwrap();
    find(&tree, "type", "overlay").cloned()
}

fn calls(host: &FakeHost, method: &str) -> Vec<Value> {
    let suffix = format!(".{method}");
    let calls = host.owner_calls.lock().unwrap();
    let mut matching = Vec::new();
    for (name, input) in calls.iter() {
        if name.ends_with(&suffix) {
            matching.push(input.clone());
        }
    }
    matching
}

fn create(host: &FakeHost, name: &str) {
    act(
        host,
        "new_room.create",
        json!({ "fields": { "dyna.ui.new-room.name.1": name } }),
    );
}

fn open_with(host: &FakeHost, profile: &str) {
    act(host, "new_room.open", json!({}));
    act(host, "new_room.profile", json!({ "profile": profile }));
}

fn fail(host: &FakeHost, method: &str, message: &str) {
    host.failing
        .lock()
        .unwrap()
        .insert(method.to_owned(), message.to_owned());
}

fn rooms(names: &[&str]) -> Vec<RoomView> {
    let mut rooms = Vec::new();
    for name in names {
        rooms.push(RoomView {
            id: format!("id-{name}"),
            name: (*name).to_owned(),
            paused: false,
        });
    }
    rooms
}

#[test]
fn the_name_problem_covers_each_rule() {
    let taken = rooms(&["dyna"]);
    for bad in ["", "-lab", ".lab", "my lab", "läb", "a".repeat(65).as_str()] {
        assert_eq!(name_problem(bad, &taken), Some(PATTERN), "{bad}");
    }
    for reserved in ["root", "parent", "children", "siblings"] {
        assert_eq!(
            name_problem(reserved, &taken),
            Some("This name is reserved.")
        );
    }
    assert_eq!(
        name_problem("dyna", &taken),
        Some("This name is already in use.")
    );
    for good in ["lab", "Lab-2", "a.b_c", "a".repeat(64).as_str()] {
        assert_eq!(name_problem(good, &taken), None, "{good}");
    }
}

#[test]
fn the_rail_tile_opens_the_modal() {
    let host = FakeHost::default();
    let tree = serde_json::to_value(render(&host, "left_rail")).unwrap();
    let tile = find(&tree, "id", "dyna.ui.rail.new-room").unwrap();
    assert_eq!(tile["action_id"], "new_room.open");
    assert_eq!(tile["tooltip"], "Create a room");
    assert!(modal(&host).is_none());
    act(&host, "new_room.open", json!({}));
    let overlay = modal(&host).unwrap();
    assert_eq!(overlay["dim_backdrop"], true);
    assert_eq!(overlay["dismiss"]["action_id"], "new_room.cancel");
    assert!(find(&overlay, "id", "dyna.ui.new-room.cancel").is_some());
    assert!(find(&overlay, "value", "Create a room").is_some());
    let intro =
        "Each room is one feed with its own root session. Root starts as soon as the room exists.";
    assert!(find(&overlay, "value", intro).is_some());
}

#[test]
fn create_room_waits_for_a_profile() {
    let host = FakeHost::default();
    act(&host, "new_room.open", json!({}));
    let overlay = modal(&host).unwrap();
    let create = find(&overlay, "id", "dyna.ui.new-room.create").unwrap();
    assert_eq!(create["disabled"], true);
    let picker = find(&overlay, "id", "dyna.ui.new-room.profile").unwrap();
    assert_eq!(picker["label"], "Choose a profile");
    assert_eq!(picker["items"][0]["payload"], json!({ "profile": "opus" }));
    assert_eq!(picker["items"][1]["subtitle"], "claude-sonnet");
    act(&host, "new_room.profile", json!({ "profile": "opus" }));
    let overlay = modal(&host).unwrap();
    let create = find(&overlay, "id", "dyna.ui.new-room.create").unwrap();
    assert_eq!(create["disabled"], false);
    let picker = find(&overlay, "id", "dyna.ui.new-room.profile").unwrap();
    assert_eq!(picker["label"], "opus");
    assert_eq!(picker["items"][0]["active"], true);
}

#[test]
fn with_no_profile_the_form_says_where_to_add_one() {
    let host = FakeHost::default();
    *host.profiles.lock().unwrap() = Some(json!([]));
    act(&host, "new_room.open", json!({}));
    let overlay = modal(&host).unwrap();
    let hint = "Add a profile in Settings > Profiles before continuing.";
    assert!(find(&overlay, "value", hint).is_some());
    assert!(find(&overlay, "id", "dyna.ui.new-room.profile").is_none());
    let create = find(&overlay, "id", "dyna.ui.new-room.create").unwrap();
    assert_eq!(create["disabled"], true);
}

#[test]
fn the_hint_names_the_address_and_turns_into_the_problem() {
    let host = FakeHost::default();
    open_with(&host, "opus");
    let rule = "Use letters, digits, dots, underscores or hyphens.";
    let overlay = modal(&host).unwrap();
    assert_eq!(find(&overlay, "value", rule).unwrap()["tone"], "muted");
    create(&host, "my lab");
    let overlay = modal(&host).unwrap();
    assert_eq!(find(&overlay, "value", PATTERN).unwrap()["tone"], "danger");
    assert!(calls(&host, "create_room").is_empty());
    fail(&host, "create_room", "unknown profile 'opus'");
    create(&host, "lab");
    let overlay = modal(&host).unwrap();
    let address = find(&overlay, "value", "Agents address it as #lab.").unwrap();
    assert_eq!(address["tone"], "muted");
    let error = find(&overlay, "value", "unknown profile 'opus'").unwrap();
    assert_eq!(error["tone"], "danger");
}

#[test]
fn create_sends_the_name_and_root_profile_then_opens_the_room() {
    let host = FakeHost::default();
    open_with(&host, "sonnet");
    create(&host, " lab ");
    assert_eq!(
        calls(&host, "create_room"),
        vec![json!({ "name": "lab", "root_profile": "sonnet" })]
    );
    assert!(modal(&host).is_none());
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r9"));
    assert_eq!(last_view(&host), "dyna.room");
    let released = calls(&host, "register_keybindings");
    assert_eq!(released.last().unwrap()["bindings"], json!([]));
}

#[test]
fn cancel_and_escape_close_the_modal_and_release_escape() {
    let host = FakeHost::default();
    act(&host, "new_room.open", json!({}));
    let bound = calls(&host, "register_keybindings");
    let binding = &bound.last().unwrap()["bindings"][0];
    assert_eq!(binding["chord"], "escape");
    assert_eq!(binding["action_id"], "new_room.cancel");
    act(&host, "new_room.cancel", Value::Null);
    assert!(modal(&host).is_none());
    let released = calls(&host, "register_keybindings");
    assert_eq!(released.last().unwrap()["bindings"], json!([]));
}

#[test]
fn reopening_starts_a_fresh_form() {
    let host = FakeHost::default();
    open_with(&host, "opus");
    act(&host, "new_room.cancel", Value::Null);
    act(&host, "new_room.open", json!({}));
    let overlay = modal(&host).unwrap();
    assert!(find(&overlay, "field_id", "dyna.ui.new-room.name.2").is_some());
    let picker = find(&overlay, "id", "dyna.ui.new-room.profile").unwrap();
    assert_eq!(picker["label"], "Choose a profile");
}

#[test]
fn the_first_room_form_lists_the_profiles_on_every_draw() {
    let host = FakeHost::default();
    *host.rooms.lock().unwrap() = Some(json!([]));
    *host.profiles.lock().unwrap() = Some(json!([]));
    let hint = "Add a profile in Settings > Profiles before continuing.";
    assert!(find(&modal(&host).unwrap(), "value", hint).is_some());
    *host.profiles.lock().unwrap() = None;
    let overlay = modal(&host).unwrap();
    assert!(find(&overlay, "value", hint).is_none());
    let picker = find(&overlay, "id", "dyna.ui.new-room.profile").unwrap();
    assert_eq!(picker["items"].as_array().unwrap().len(), 2);
}

#[test]
fn the_first_room_shows_the_form_with_no_way_out() {
    let host = FakeHost::default();
    *host.rooms.lock().unwrap() = Some(json!([]));
    let overlay = modal(&host).unwrap();
    assert_eq!(overlay["dismiss"], Value::Null);
    assert!(find(&overlay, "id", "dyna.ui.new-room.cancel").is_none());
    assert!(find(&overlay, "id", "dyna.ui.new-room.close").is_none());
    assert!(find(&overlay, "value", "Create your first room").is_some());
    act(&host, "new_room.profile", json!({ "profile": "opus" }));
    let fields = json!({ "fields": { "dyna.ui.new-room.name.0": "first" } });
    act(&host, "new_room.create", fields);
    assert_eq!(
        calls(&host, "create_room"),
        vec![json!({ "name": "first", "root_profile": "opus" })]
    );
}

#[test]
fn new_room_runtime_picker_passes_selected_runtime_to_create_room() {
    let host = FakeHost::default();
    act(&host, "new_room.open", Value::Null);
    let overlay = modal(&host).unwrap();
    let runtime = find(&overlay, "id", "dyna.ui.new-room.runtime").unwrap();
    assert_eq!(runtime["label"], "Default (This machine)");
    act(&host, "new_room.profile", json!({ "profile": "opus" }));
    act(&host, "new_room.runtime", json!({ "runtime": "cloudflare" }));
    let fields = json!({ "fields": { "dyna.ui.new-room.name.1": "cloud-room" } });
    act(&host, "new_room.create", fields);
    assert_eq!(
        calls(&host, "create_room"),
        vec![json!({
            "name": "cloud-room",
            "root_profile": "opus",
            "runtime": "cloudflare",
        })]
    );
}

#[test]
fn new_room_with_valid_repo_creates_room_and_registers_repo() {
    let host = FakeHost::default();
    open_with(&host, "sonnet");
    let overlay = modal(&host).unwrap();
    assert!(find(&overlay, "field_id", "dyna.ui.new-room.repo.1").is_some());
    assert!(find(&overlay, "value", "Optional").is_some());
    assert!(
        find(
            &overlay,
            "value",
            "Sessions in the room clone it. If adding it fails, the room still exists."
        )
        .is_some()
    );
    act(
        &host,
        "new_room.create",
        json!({
            "form": 1,
            "fields": {
                "dyna.ui.new-room.name.1": "lab",
                "dyna.ui.new-room.repo.1": " resident-labs/dynacho ",
            }
        }),
    );
    assert_eq!(
        calls(&host, "create_room"),
        vec![json!({ "name": "lab", "root_profile": "sonnet" })]
    );
    assert_eq!(
        calls(&host, "register_repo"),
        vec![json!({
            "room_id": "r9",
            "repo": "resident-labs/dynacho",
        })]
    );
    assert!(modal(&host).is_none());
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r9"));

    act(
        &host,
        "new_room.create",
        json!({
            "form": 1,
            "fields": { "dyna.ui.new-room.name.1": "lab" }
        }),
    );
    assert_eq!(calls(&host, "create_room").len(), 1);
    assert!(modal(&host).is_none());
}

#[test]
fn new_room_rejects_invalid_repo_before_creating_room() {
    let host = FakeHost::default();
    open_with(&host, "opus");
    act(
        &host,
        "new_room.create",
        json!({
            "form": 1,
            "fields": {
                "dyna.ui.new-room.name.1": "lab",
                "dyna.ui.new-room.repo.1": "not-a-repo",
            }
        }),
    );
    assert!(calls(&host, "create_room").is_empty());
    assert!(calls(&host, "register_repo").is_empty());
    let overlay = modal(&host).unwrap();
    assert_eq!(
        find(&overlay, "value", crate::repos::REPO_PATTERN_PROBLEM).unwrap()["tone"],
        "danger"
    );
}

#[test]
fn new_room_repo_failure_shows_inline_error_and_retry_succeeds() {
    let host = FakeHost::default();
    open_with(&host, "opus");
    fail(&host, "register_repo", "already registered to room r1");
    act(
        &host,
        "new_room.create",
        json!({
            "form": 1,
            "fields": {
                "dyna.ui.new-room.name.1": "lab",
                "dyna.ui.new-room.repo.1": "resident-labs/dynacho",
            }
        }),
    );
    let overlay = modal(&host).unwrap();
    assert!(find(&overlay, "value", "Room created").is_some());
    assert!(find(&overlay, "value", "Optional").is_none());
    assert!(find(&overlay, "value", "owner/name").is_none());
    assert_eq!(
        find(&overlay, "value", "already registered to room r1").unwrap()["tone"],
        "danger"
    );
    let retry = find(&overlay, "id", "dyna.ui.new-room.retry-repo").unwrap();
    assert_eq!(retry["action_id"], "new_room.retry_repo");
    assert_eq!(retry["payload"], json!({ "form": 1, "room_id": "r9" }));

    host.failing.lock().unwrap().remove("register_repo");
    act(
        &host,
        "new_room.retry_repo",
        json!({
            "form": 1,
            "room_id": "r9",
            "fields": { "dyna.ui.new-room.repo.1": "resident-labs/nacho" }
        }),
    );
    assert_eq!(calls(&host, "create_room").len(), 1);
    assert_eq!(
        calls(&host, "register_repo").last().unwrap(),
        &json!({ "room_id": "r9", "repo": "resident-labs/nacho" })
    );
    assert!(modal(&host).is_none());
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r9"));
}

#[test]
fn new_room_ignores_queued_create_and_repeat_retry_actions() {
    let host = FakeHost::default();
    open_with(&host, "opus");
    fail(&host, "register_repo", "already registered to room r1");
    let create_payload = json!({
        "form": 1,
        "fields": {
            "dyna.ui.new-room.name.1": "lab",
            "dyna.ui.new-room.repo.1": "resident-labs/dynacho",
        }
    });
    act(&host, "new_room.create", create_payload.clone());
    act(&host, "new_room.create", create_payload);
    assert_eq!(calls(&host, "create_room").len(), 1);
    assert_eq!(calls(&host, "register_repo").len(), 1);

    host.failing.lock().unwrap().remove("register_repo");
    let retry_payload = json!({
        "form": 1,
        "room_id": "r9",
        "fields": { "dyna.ui.new-room.repo.1": "resident-labs/nacho" }
    });
    act(&host, "new_room.retry_repo", retry_payload.clone());
    act(&host, "new_room.retry_repo", retry_payload);
    assert_eq!(calls(&host, "register_repo").len(), 2);
    assert!(modal(&host).is_none());
}

#[test]
fn new_room_partial_failure_can_open_created_room_and_stale_retry_is_noop() {
    let host = FakeHost::default();
    open_with(&host, "opus");
    fail(&host, "register_repo", "github unavailable");
    act(
        &host,
        "new_room.create",
        json!({
            "form": 1,
            "fields": {
                "dyna.ui.new-room.name.1": "lab",
                "dyna.ui.new-room.repo.1": "resident-labs/dynacho",
            }
        }),
    );
    assert_eq!(calls(&host, "create_room").len(), 1);
    act(
        &host,
        "new_room.open_created",
        json!({ "form": 1, "room_id": "r9" }),
    );
    assert_eq!(calls(&host, "create_room").len(), 1);
    assert_eq!(calls(&host, "register_repo").len(), 1);
    assert!(modal(&host).is_none());
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r9"));
    assert_eq!(last_view(&host), "dyna.room");

    act(&host, "new_room.open", Value::Null);
    act(
        &host,
        "new_room.retry_repo",
        json!({
            "form": 1,
            "room_id": "r9",
            "fields": { "dyna.ui.new-room.repo.1": "resident-labs/dynacho" }
        }),
    );
    assert_eq!(calls(&host, "register_repo").len(), 1);
}

#[test]
fn first_room_empty_profiles_offers_profiles_action_and_restores_after_settings() {
    let host = FakeHost::default();
    *host.rooms.lock().unwrap() = Some(json!([]));
    *host.profiles.lock().unwrap() = Some(json!([]));
    super::rail::seed_studio(&host, json!({ "active_view": "home" }));

    let overlay = modal(&host).unwrap();
    assert_eq!(overlay["dismiss"], Value::Null);
    assert!(find(&overlay, "id", "dyna.ui.new-room.close").is_none());
    let btn = find(&overlay, "id", "dyna.ui.new-room.open-profiles").unwrap();
    assert_eq!(btn["action_id"], crate::settings::ACTION_SET_TAB);
    assert_eq!(btn["payload"], json!({ "tab": "profiles" }));

    act(
        &host,
        btn["action_id"].as_str().unwrap(),
        btn["payload"].clone(),
    );
    assert_eq!(last_view(&host), "dyna.settings");
    assert_eq!(block_on(store::settings_tab(&host)).unwrap(), "profiles");

    super::rail::seed_studio(&host, json!({ "active_view": "dyna.settings" }));
    assert!(modal(&host).is_none());
    *host.profiles.lock().unwrap() = None;
    assert!(modal(&host).is_none());

    super::rail::seed_studio(&host, json!({ "active_view": "home" }));
    let restored = modal(&host).unwrap();
    assert_eq!(restored["dismiss"], Value::Null);
    assert!(find(&restored, "id", "dyna.ui.new-room.open-profiles").is_none());
    let picker = find(&restored, "id", "dyna.ui.new-room.profile").unwrap();
    assert_eq!(picker["items"].as_array().unwrap().len(), 2);
}

#[test]
fn first_room_stays_mandatory_outside_settings_and_rail_plus_returns_home() {
    let host = FakeHost::default();
    *host.rooms.lock().unwrap() = Some(json!([]));
    super::rail::seed_studio(&host, json!({ "active_view": "plugins" }));
    assert_eq!(modal(&host).unwrap()["dismiss"], Value::Null);

    super::rail::seed_studio(&host, json!({ "active_view": "dyna.settings" }));
    assert!(modal(&host).is_none());
    let tree = serde_json::to_value(render(&host, "left_rail")).unwrap();
    let plus = find(&tree, "id", "dyna.ui.rail.new-room").unwrap();
    assert_eq!(plus["action_id"], "ui.select_home");
    act(
        &host,
        plus["action_id"].as_str().unwrap(),
        plus["payload"].clone(),
    );
    assert_eq!(last_view(&host), "home");
}

#[test]
fn open_profiles_button_is_omitted_for_normal_rooms_and_profile_errors() {
    let host = FakeHost::default();
    *host.profiles.lock().unwrap() = Some(json!([]));
    super::rail::seed_studio(&host, json!({ "active_view": "dyna.settings" }));
    act(&host, "new_room.open", Value::Null);
    let normal = modal(&host).unwrap();
    assert!(find(&normal, "id", "dyna.ui.new-room.open-profiles").is_none());
    assert_eq!(normal["dismiss"]["action_id"], "new_room.cancel");

    let empty = FakeHost::default();
    *empty.rooms.lock().unwrap() = Some(json!([]));
    fail(&empty, "list_profiles", "profiles service down");
    let errored = modal(&empty).unwrap();
    assert!(find(&errored, "value", "Couldn't load profiles: profiles service down").is_some());
    assert!(find(&errored, "id", "dyna.ui.new-room.open-profiles").is_none());
}
