use serde_json::Value;

use super::{FakeHost, SHELL, seed};
use crate::host::block_on;
use crate::settings::{self, ACTION_NEW, Ui};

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
    assert!(!has(&root, "ROOM DEFAULTS"));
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
    for owner in ["create", "remove", "ui_action"] {
        assert!(!methods.contains(&owner), "{owner}");
    }
}
