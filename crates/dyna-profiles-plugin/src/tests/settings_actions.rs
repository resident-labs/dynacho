use nacho_contracts::ui::UiActionReq;
use serde_json::{Map, Value, json};

use super::settings::{find, render, texts};
use super::{FakeHost, call, seed};
use crate::host::block_on;
use crate::manifest::{ID, SERVICE};
use crate::settings::{
    self, ACTION_CLOSE, ACTION_DELETE, ACTION_DELETE_ASK, ACTION_HOST_DEFAULT, ACTION_NEW,
    ACTION_OPEN, ACTION_PROVIDER, ACTION_ROOM_DEFAULT, ACTION_SAVE, ACTION_SEARCH, ACTION_THINKING,
    Ui, field_id,
};

fn act(host: &FakeHost, ui: &Ui, action_id: &str, payload: Value) -> bool {
    let req = UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    };
    block_on(settings::handle_action(host, ui, req)).ok
}

fn generation(ui: &Ui) -> u64 {
    ui.get().editor.unwrap().generation
}

fn save(host: &FakeHost, ui: &Ui, values: &[(&str, &str)]) -> bool {
    let g = generation(ui);
    let fields: Map<String, Value> = values
        .iter()
        .map(|(kind, value)| (field_id(kind, g), json!(value)))
        .collect();
    act(
        host,
        ui,
        ACTION_SAVE,
        json!({ "generation": g, "fields": fields }),
    )
}

fn error_text(host: &FakeHost, ui: &Ui) -> Vec<String> {
    let root = render(host, ui);
    let mut out = Vec::new();
    collect_danger(&root, &mut out);
    out
}

fn collect_danger(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            if map.get("tone").and_then(Value::as_str) == Some("danger")
                && let Some(text) = map.get("value").and_then(Value::as_str)
            {
                out.push(text.to_owned());
            }
            map.values().for_each(|child| collect_danger(child, out));
        }
        Value::Array(items) => items.iter().for_each(|child| collect_danger(child, out)),
        _ => {}
    }
}

#[test]
fn opening_a_profile_fills_its_editor_and_opening_it_again_closes_it() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" })));
    let g = generation(&ui);
    let root = render(&host, &ui);
    let model = find(&root, "field_id", &field_id("model", g)).unwrap();
    assert_eq!(model["value"], "claude-opus-4-5");
    let taste = find(&root, "field_id", &field_id("taste", g)).unwrap();
    assert_eq!(taste["value"], "8");
    assert!(find(&root, "field_id", &field_id("name", g)).is_none());
    assert!(find(&root, "field_id", &field_id("cap", g)).is_none());
    assert_eq!(
        find(&root, "id", &format!("profile-thinking-{g}")).unwrap()["label"],
        "High"
    );
    assert!(find(&root, "action_id", ACTION_DELETE_ASK).is_some());
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    assert!(ui.get().editor.is_none());
}

#[test]
fn every_opened_editor_gets_fresh_field_ids() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    let first = generation(&ui);
    act(&host, &ui, ACTION_CLOSE, json!({}));
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    assert_ne!(first, generation(&ui));
}

#[test]
fn the_provider_picker_offers_both_accounts_and_only_connected_api_keys() {
    let host = FakeHost::new();
    let ui = Ui::default();
    act(&host, &ui, ACTION_NEW, json!({}));
    let g = generation(&ui);
    let root = render(&host, &ui);
    let picker = find(&root, "id", &format!("profile-provider-{g}")).unwrap();
    assert_eq!(picker["label"], "Claude");
    let labels: Vec<&str> = picker["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["Claude", "ChatGPT", "OpenRouter"]);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Runs on your Claude account")
    );
    let pick = json!({ "generation": g, "route": "api_key", "provider": "openrouter" });
    assert!(act(&host, &ui, ACTION_PROVIDER, pick));
    let root = render(&host, &ui);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Runs on your OpenRouter API key")
    );
    let model = find(&root, "field_id", &field_id("model", g)).unwrap();
    assert_eq!(model["placeholder"], "e.g. some/model");
}

#[test]
fn creating_a_profile_saves_it_and_opens_it() {
    let host = FakeHost::new();
    let ui = Ui::default();
    act(&host, &ui, ACTION_NEW, json!({}));
    let g = generation(&ui);
    act(
        &host,
        &ui,
        ACTION_THINKING,
        json!({ "generation": g, "thinking": "low" }),
    );
    let ok = save(
        &host,
        &ui,
        &[
            ("name", "cheap"),
            ("model", "claude-haiku-4-5"),
            ("description", "routine fixes"),
            ("cost", "9"),
        ],
    );
    assert!(ok);
    let got = call(&host, "get", json!({ "name": "cheap" })).unwrap()["profile"].clone();
    assert_eq!(got["route"], "accounts");
    assert_eq!(got["provider"], "anthropic");
    assert_eq!(got["thinking"], "low");
    assert_eq!(got["ratings"]["cost"], 9);
    assert_eq!(got["ratings"]["taste"], 0);
    assert!(got.get("max_concurrent").is_none());
    let state = ui.get();
    assert_eq!(state.editor.unwrap().existing.as_deref(), Some("cheap"));
    assert_eq!(state.notice.as_deref(), Some("Created cheap."));
}

#[test]
fn a_bad_field_shows_one_plain_line_under_it_and_saves_nothing() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_NEW, json!({}));
    let cases: [(&[(&str, &str)], &str); 6] = [
        (&[("model", "m")], "Enter a name."),
        (&[("name", "bad name"), ("model", "m")], "A profile name is"),
        (&[("name", "fresh")], "Enter the model's ID."),
        (
            &[("name", "fresh"), ("model", "m"), ("taste", "11")],
            "Taste is a whole number from 1 to 10, or empty.",
        ),
        (
            &[("name", "fresh"), ("model", "m"), ("cost", "0")],
            "Cost is a whole number from 1 to 10, or empty.",
        ),
        (
            &[("name", "opus"), ("model", "m")],
            "A profile with this name already exists.",
        ),
    ];
    for (values, expected) in cases {
        assert!(!save(&host, &ui, values));
        let errors = error_text(&host, &ui);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with(expected), "{errors:?}");
    }
    assert!(call(&host, "get", json!({ "name": "fresh" })).is_err());
}

#[test]
fn saving_an_open_profile_updates_it_and_says_saved() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    let ok = save(
        &host,
        &ui,
        &[
            ("model", "claude-opus-5"),
            ("description", "careful"),
            ("taste", "10"),
        ],
    );
    assert!(ok);
    let got = call(&host, "get", json!({ "name": "opus" })).unwrap()["profile"].clone();
    assert_eq!(got["model"], "claude-opus-5");
    assert_eq!(got["ratings"]["taste"], 10);
    assert_eq!(got["max_concurrent"], 2);
    assert!(ui.get().editor.unwrap().saved);
    assert!(texts(&render(&host, &ui)).iter().any(|t| t == "Saved."));
}

#[test]
fn delete_asks_first_and_then_removes_the_profile() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "router" }));
    let g = generation(&ui);
    act(&host, &ui, ACTION_DELETE_ASK, json!({ "generation": g }));
    let root = render(&host, &ui);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Delete router? This can't be undone.")
    );
    assert!(call(&host, "get", json!({ "name": "router" })).is_ok());
    assert!(act(&host, &ui, ACTION_DELETE, json!({ "generation": g })));
    assert!(call(&host, "get", json!({ "name": "router" })).is_err());
    let state = ui.get();
    assert!(state.editor.is_none());
    assert_eq!(state.notice.as_deref(), Some("Deleted router."));
}

#[test]
fn a_default_profile_is_not_offered_for_deletion() {
    let host = FakeHost::new();
    seed(&host);
    call(&host, "set_host_default", json!({ "profile": "opus" })).unwrap();
    let pick = json!({ "room_id": "room_1", "profile": "opus" });
    call(&host, "set_room_default", pick).unwrap();
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    let root = render(&host, &ui);
    assert!(find(&root, "action_id", ACTION_DELETE_ASK).is_none());
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Default of the host, dyna, so it can't be deleted")
    );
    let g = generation(&ui);
    assert!(!act(&host, &ui, ACTION_DELETE, json!({ "generation": g })));
    assert!(call(&host, "get", json!({ "name": "opus" })).is_ok());
    assert_eq!(error_text(&host, &ui).len(), 1);
}

#[test]
fn an_action_from_a_closed_form_changes_nothing() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    let stale = generation(&ui);
    act(&host, &ui, ACTION_OPEN, json!({ "name": "router" }));
    assert!(!act(
        &host,
        &ui,
        ACTION_DELETE,
        json!({ "generation": stale })
    ));
    assert!(call(&host, "get", json!({ "name": "router" })).is_ok());
    assert!(call(&host, "get", json!({ "name": "opus" })).is_ok());
}

#[test]
fn picking_a_room_default_stores_it_and_none_clears_it() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    let pick = json!({ "room_id": "room_2", "profile": "router" });
    assert!(act(&host, &ui, ACTION_ROOM_DEFAULT, pick));
    let got = call(&host, "get_room_default", json!({ "room_id": "room_2" })).unwrap();
    assert_eq!(got["profile"], "router");
    let clear = json!({ "room_id": "room_2", "profile": null });
    assert!(act(&host, &ui, ACTION_ROOM_DEFAULT, clear));
    let got = call(&host, "get_room_default", json!({ "room_id": "room_2" })).unwrap();
    assert!(got["profile"].is_null());
}

#[test]
fn picking_the_host_default_stores_it() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    assert!(act(
        &host,
        &ui,
        ACTION_HOST_DEFAULT,
        json!({ "profile": "router" })
    ));
    let got = call(&host, "get_host_default", json!({})).unwrap();
    assert_eq!(got["profile"], "router");
    assert!(!act(
        &host,
        &ui,
        ACTION_HOST_DEFAULT,
        json!({ "profile": "ghost" })
    ));
    let errors = error_text(&host, &ui);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].starts_with("The default didn't change: No profile named 'ghost'"));
    assert!(act(
        &host,
        &ui,
        ACTION_HOST_DEFAULT,
        json!({ "profile": null })
    ));
    assert!(ui.get().room_error.is_none());
    let got = call(&host, "get_host_default", json!({})).unwrap();
    assert!(got["profile"].is_null());
}

#[test]
fn search_filters_rows_and_clear_resets_the_field() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_SEARCH, json!({ "value": "openrouter" }));
    let root = render(&host, &ui);
    assert!(find(&root, "id", "profile-router").is_some());
    assert!(find(&root, "id", "profile-opus").is_none());
    assert!(texts(&root).iter().any(|t| t == "1 OF 2 MATCH"));
    act(
        &host,
        &ui,
        ACTION_SEARCH,
        json!({ "value": "nothing-like-it" }),
    );
    assert!(
        texts(&render(&host, &ui))
            .iter()
            .any(|t| t == "No profile matches “nothing-like-it”.")
    );
    act(&host, &ui, ACTION_SEARCH, json!({ "value": "" }));
    let root = render(&host, &ui);
    assert!(find(&root, "field_id", "profiles_search_1").is_some());
    assert!(texts(&root).iter().any(|t| t == "PROFILES · 2"));
}
