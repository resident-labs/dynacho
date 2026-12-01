use serde_json::{Value, json};

use super::{FakeHost, SHELL, call, seed};
use crate::host::block_on;
use crate::settings::{self, ACTION_NEW, ACTION_ROOM_DEFAULT, Ui};

pub(super) fn render(host: &FakeHost, ui: &Ui) -> Value {
    serde_json::to_value(block_on(settings::render(host, ui)).root).unwrap()
}

pub(super) fn texts(node: &Value) -> Vec<String> {
    let mut out = Vec::new();
    collect(node, &mut out);
    out
}

fn collect(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            for key in ["value", "title", "label", "subtitle"] {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    out.push(text.to_owned());
                }
            }
            map.values().for_each(|child| collect(child, out));
        }
        Value::Array(items) => items.iter().for_each(|child| collect(child, out)),
        _ => {}
    }
}

pub(super) fn find<'a>(node: &'a Value, key: &str, wanted: &str) -> Option<&'a Value> {
    match node {
        Value::Object(map) => {
            if map.get(key).and_then(Value::as_str) == Some(wanted) {
                return Some(node);
            }
            map.values().find_map(|child| find(child, key, wanted))
        }
        Value::Array(items) => items.iter().find_map(|child| find(child, key, wanted)),
        _ => None,
    }
}

fn has(node: &Value, text: &str) -> bool {
    texts(node).iter().any(|t| t == text)
}

#[test]
fn the_section_registers_after_accounts_in_settings() {
    let host = FakeHost::new();
    block_on(settings::register(&host));
    let section = host.calls_to(SHELL, "register_settings_section").remove(0);
    assert_eq!(section["id"], "profiles");
    assert_eq!(section["label"], "Profiles");
    assert_eq!(section["slot"], settings::SLOT);
    assert!(section["order"].as_i64().unwrap() > 0);
    let provider = host.calls_to(SHELL, "register_slot_provider").remove(0);
    assert_eq!(provider["service"], crate::manifest::SERVICE);
    assert_eq!(provider["slot"], settings::SLOT);
}

#[test]
fn with_no_profiles_it_explains_them_and_offers_new_profile() {
    let host = FakeHost::new();
    let root = render(&host, &Ui::default());
    assert!(has(&root, "No profiles yet"));
    assert!(find(&root, "action_id", ACTION_NEW).is_some());
    assert!(!has(&root, "ROOM DEFAULTS"));
    assert!(find(&root, "field_id", "profiles_search_0").is_none());
}

#[test]
fn each_profile_is_a_row_with_provider_model_and_route() {
    let host = FakeHost::new();
    seed(&host);
    let root = render(&host, &Ui::default());
    let all = texts(&root);
    let opus = all.iter().position(|t| t == "opus").unwrap();
    let router = all.iter().position(|t| t == "router").unwrap();
    assert!(opus < router);
    assert!(has(&root, "PROFILES · 2"));
    assert!(has(&root, "Claude · claude-opus-4-5 · account"));
    assert!(has(&root, "OpenRouter · some/model · API key"));
    assert!(has(&root, "for tests"));
    assert!(find(&root, "field_id", "profiles_search_0").is_some());
}

#[test]
fn room_defaults_list_every_room_with_a_picker_of_profiles() {
    let host = FakeHost::new();
    seed(&host);
    call(
        &host,
        "set_room_default",
        json!({ "room_id": "room_1", "profile": "opus" }),
    )
    .unwrap();
    let root = render(&host, &Ui::default());
    assert!(has(&root, "ROOM DEFAULTS"));
    assert!(has(&root, "Its own default"));
    assert!(has(&root, "Host default"));
    assert!(has(
        &root,
        "Not set: a room without its own default has none"
    ));
    assert!(has(&root, "No default profile"));
    assert!(has(&root, "Paused"));
    let picker = find(&root, "id", "room-default-room_1").unwrap();
    assert_eq!(picker["label"], "opus");
    let items = picker["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["label"], "No default");
    assert_eq!(items[1]["action_id"], ACTION_ROOM_DEFAULT);
    assert_eq!(items[1]["active"], true);
}

#[test]
fn rooms_without_their_own_default_show_the_host_default() {
    let host = FakeHost::new();
    seed(&host);
    call(&host, "set_host_default", json!({ "profile": "opus" })).unwrap();
    call(
        &host,
        "set_room_default",
        json!({ "room_id": "room_1", "profile": "router" }),
    )
    .unwrap();
    let root = render(&host, &Ui::default());
    let all = texts(&root);
    let host_row = all.iter().position(|t| t == "Host default").unwrap();
    let first_room = all.iter().position(|t| t == "dyna").unwrap();
    assert!(host_row < first_room);
    assert!(has(&root, "Used by web"));
    assert_eq!(find(&root, "id", "host-default").unwrap()["label"], "opus");
    assert!(has(&root, "Uses the host default"));
    let web = find(&root, "id", "room-default-room_2").unwrap();
    assert_eq!(web["label"], "opus");
    assert_eq!(web["items"][0]["label"], "Use the host default");
    assert_eq!(web["items"][0]["active"], true);
    assert_eq!(
        find(&root, "id", "room-default-room_1").unwrap()["label"],
        "router"
    );
}

#[test]
fn update_and_remove_are_direct_owner_methods() {
    let host = FakeHost::new();
    seed(&host);
    let mut changed = super::profile("opus", "anthropic", "accounts", "claude-sonnet-4-5");
    changed["description"] = json!("cheaper");
    call(&host, "update", json!({ "profile": changed })).unwrap();
    let got = call(&host, "get", json!({ "name": "opus" })).unwrap();
    assert_eq!(got["profile"]["model"], "claude-sonnet-4-5");
    let missing = super::profile("ghost", "anthropic", "accounts", "claude-sonnet-4-5");
    let err = call(&host, "update", json!({ "profile": missing })).unwrap_err();
    assert_eq!(err.code, "profile_not_found");
    call(&host, "set_host_default", json!({ "profile": "opus" })).unwrap();
    let in_use = call(&host, "remove", json!({ "name": "opus" })).unwrap_err();
    assert_eq!(in_use.code, "profile_in_use");
    call(&host, "set_host_default", json!({ "profile": null })).unwrap();
    let removed = call(&host, "remove", json!({ "name": "opus" })).unwrap();
    assert_eq!(removed["removed"], true);
    assert!(call(&host, "get", json!({ "name": "opus" })).is_err());
    assert!(
        host.calls_to(crate::manifest::OPS_SERVICE, "op_submit")
            .is_empty()
    );
}

#[test]
fn the_owner_methods_stay_off_the_link_allowlist() {
    let host = FakeHost::new();
    block_on(crate::link::register_allowlist(&host));
    let allow = host
        .calls_to(crate::manifest::LINK_SERVICE, "allow")
        .remove(0);
    let methods: Vec<&str> = allow["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    for owner in [
        "create",
        "update",
        "remove",
        "set_room_default",
        "ui_action",
    ] {
        assert!(!methods.contains(&owner), "{owner}");
    }
}
