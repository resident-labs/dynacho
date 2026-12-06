use dyna_accounts_contracts::{AccountProvider, AuthKind, ModelOption, ProviderCapability};
use nacho_contracts::ui::UiActionReq;
use serde_json::{Map, Value, json};

use super::settings::{find, render, texts};
use super::{FakeHost, TEST_POOL_SERVICE, call, create, profile, seed};
use crate::host::block_on;
use crate::manifest::{ID, SERVICE};
use crate::settings::{
    self, ACTION_CLOSE, ACTION_CODEMODE_ONLY, ACTION_DELETE, ACTION_DELETE_ASK, ACTION_MODEL,
    ACTION_NEW, ACTION_OPEN, ACTION_PROVIDER, ACTION_SAVE, ACTION_SEARCH, ACTION_THINKING,
    EditorStatus, Ui, field_id,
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
    let model = find(&root, "id", &format!("profile-model-{g}-anthropic")).unwrap();
    assert_eq!(model["label"], "claude-opus-4-5");
    assert!(find(&root, "field_id", &field_id("model", g)).is_none());
    let taste = find(&root, "field_id", &field_id("taste", g)).unwrap();
    assert_eq!(taste["value"], "8");
    assert!(find(&root, "field_id", &field_id("name", g)).is_none());
    assert!(find(&root, "field_id", &field_id("cap", g)).is_none());
    assert_eq!(
        find(&root, "id", &format!("profile-thinking-{g}")).unwrap()["label"],
        "High"
    );
    assert!(find(&root, "action_id", ACTION_DELETE_ASK).is_some());
    let all = texts(&root);
    let hint = "1 to 10, higher is better. Empty means not rated. Thrift: higher is cheaper.";
    let ratings = all.iter().position(|t| t == "Ratings").unwrap();
    assert_eq!(all[ratings + 1], hint);
    assert!(all.iter().any(|t| t == "Thrift"));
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
fn the_provider_picker_offers_account_providers() {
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
    assert_eq!(labels, ["Claude", "ChatGPT", "OpenCode Go"]);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Runs on your Claude account")
    );
    let pick = json!({ "generation": g, "provider": "openai" });
    assert!(act(&host, &ui, ACTION_PROVIDER, pick));
    let root = render(&host, &ui);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Runs on your ChatGPT account")
    );
    let model = find(&root, "id", &format!("profile-model-{g}-openai")).unwrap();
    assert_eq!(model["label"], "Choose a model");
}

#[test]
fn creating_a_profile_saves_it_and_opens_it() {
    let host = FakeHost::new();
    let ui = Ui::default();
    act(&host, &ui, ACTION_NEW, json!({}));
    let g = generation(&ui);
    assert!(act(
        &host,
        &ui,
        ACTION_MODEL,
        json!({ "generation": g, "model": "claude-haiku-4-5" }),
    ));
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
            ("description", "routine fixes"),
            ("cost", "9"),
        ],
    );
    assert!(ok);
    let got = call(&host, "get", json!({ "name": "cheap" })).unwrap()["profile"].clone();
    assert!(got.get("route").is_none());
    assert_eq!(got["provider"], "anthropic");
    assert_eq!(got["model"], "claude-haiku-4-5");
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
    let g = generation(&ui);
    type BadFieldCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);
    let cases: [BadFieldCase<'_>; 6] = [
        ("m", &[], "Enter a name."),
        ("m", &[("name", "bad name")], "A profile name is"),
        ("", &[("name", "fresh")], "Enter the model's ID."),
        (
            "m",
            &[("name", "fresh"), ("taste", "11")],
            "Taste is a whole number from 1 to 10, or empty.",
        ),
        (
            "m",
            &[("name", "fresh"), ("cost", "0")],
            "Thrift is a whole number from 1 to 10, or empty.",
        ),
        (
            "m",
            &[("name", "opus")],
            "A profile with this name already exists.",
        ),
    ];
    for (model, values, expected) in cases {
        assert!(act(
            &host,
            &ui,
            ACTION_MODEL,
            json!({ "generation": g, "model": model }),
        ));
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
    let mut profile = call(&host, "get", json!({ "name": "opus" })).unwrap()["profile"].clone();
    profile["context_budget"] = json!(160_000);
    super::edit(&host, json!({ "action": "update", "profile": profile })).unwrap();
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    let g = generation(&ui);
    assert!(act(
        &host,
        &ui,
        ACTION_MODEL,
        json!({ "generation": g, "model": "claude-opus-5" }),
    ));
    let ok = save(&host, &ui, &[("description", "careful"), ("taste", "10")]);
    assert!(ok);
    let got = call(&host, "get", json!({ "name": "opus" })).unwrap()["profile"].clone();
    assert_eq!(got["model"], "claude-opus-5");
    assert_eq!(got["ratings"]["taste"], 10);
    assert_eq!(got["max_concurrent"], 2);
    assert_eq!(got["context_budget"], 160_000);
    assert_eq!(ui.get().editor.unwrap().status, EditorStatus::Saved);
    assert!(texts(&render(&host, &ui)).iter().any(|t| t == "Saved."));
}

#[test]
fn codemode_switch_saves_and_is_idempotent_when_the_same_action_is_repeated() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({"name": "sol"})));
    let root = render(&host, &ui);
    let toggle = find(&root, "action_id", ACTION_CODEMODE_ONLY).unwrap();
    assert_eq!(toggle["checked"], false);
    let turn_on = toggle["payload"].clone();
    assert!(act(&host, &ui, ACTION_CODEMODE_ONLY, turn_on.clone()));
    assert!(act(&host, &ui, ACTION_CODEMODE_ONLY, turn_on));
    assert!(save(&host, &ui, &[("description", "use codemode")]));
    let stored = call(&host, "get", json!({"name": "sol"})).unwrap();
    assert_eq!(stored["profile"]["codemode_only"], true);
    let root = render(&host, &ui);
    let toggle = find(&root, "action_id", ACTION_CODEMODE_ONLY).unwrap();
    assert_eq!(toggle["checked"], true);
    assert_eq!(toggle["payload"]["checked"], false);
}

#[test]
fn delete_asks_first_and_then_removes_the_profile() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "sol" }));
    let g = generation(&ui);
    act(&host, &ui, ACTION_DELETE_ASK, json!({ "generation": g }));
    let root = render(&host, &ui);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "Delete sol? This can't be undone.")
    );
    assert!(call(&host, "get", json!({ "name": "sol" })).is_ok());
    assert!(act(&host, &ui, ACTION_DELETE, json!({ "generation": g })));
    assert!(call(&host, "get", json!({ "name": "sol" })).is_err());
    let state = ui.get();
    assert!(state.editor.is_none());
    assert_eq!(state.notice.as_deref(), Some("Deleted sol."));
}

#[test]
fn an_action_from_a_closed_form_changes_nothing() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" }));
    let stale = generation(&ui);
    act(&host, &ui, ACTION_OPEN, json!({ "name": "sol" }));
    assert!(!act(
        &host,
        &ui,
        ACTION_DELETE,
        json!({ "generation": stale })
    ));
    assert!(call(&host, "get", json!({ "name": "sol" })).is_ok());
    assert!(call(&host, "get", json!({ "name": "opus" })).is_ok());
}

#[test]
fn search_filters_rows_and_clear_resets_the_field() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    act(&host, &ui, ACTION_SEARCH, json!({ "value": "chatgpt" }));
    let root = render(&host, &ui);
    assert!(find(&root, "id", "profile-sol").is_some());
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

fn assert_listed_model_items(items: &[Value]) {
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["label"], "Claude Sonnet 4.6");
    assert_eq!(items[0]["subtitle"], "claude-sonnet-4-6");
    assert_eq!(items[0]["value"], "claude-sonnet-4-6");
    assert_eq!(items[0]["active"], false);
    assert!(items[1]["subtitle"].is_null());
    assert_eq!(items[2]["label"], "claude-haiku-4-5");
    assert!(items[2]["subtitle"].is_null());
}

#[test]
fn model_picker_renders_listed_models_and_picks_one() {
    let host = FakeHost::new();
    host.set_models(
        "anthropic",
        vec![
            ModelOption {
                id: "claude-sonnet-4-6".to_owned(),
                label: Some("Claude Sonnet 4.6".to_owned()),
            },
            ModelOption {
                id: "claude-opus-4-6".to_owned(),
                label: Some("claude-opus-4-6".to_owned()),
            },
            ModelOption {
                id: "claude-haiku-4-5".to_owned(),
                label: None,
            },
        ],
    );
    let ui = Ui::default();
    act(&host, &ui, ACTION_NEW, json!({}));
    let g = generation(&ui);
    let root = render(&host, &ui);
    let picker = find(&root, "id", &format!("profile-model-{g}-anthropic")).unwrap();
    assert_eq!(picker["label"], "Choose a model");
    assert_eq!(picker["search"], "always");
    assert_eq!(
        picker["custom_action"],
        json!({
            "service": SERVICE,
            "plugin_id": ID,
            "action_id": ACTION_MODEL,
            "payload": { "generation": g },
        })
    );
    assert_listed_model_items(picker["items"].as_array().unwrap());
    assert!(act(
        &host,
        &ui,
        ACTION_MODEL,
        json!({ "generation": g, "model": "claude-sonnet-4-6" }),
    ));
    let root = render(&host, &ui);
    let picker = find(&root, "id", &format!("profile-model-{g}-anthropic")).unwrap();
    assert_eq!(picker["label"], "Claude Sonnet 4.6");
    assert_eq!(picker["items"][0]["active"], true);
    assert!(!texts(&root).iter().any(|t| t == "Not in the list"));
}

#[test]
fn model_picker_handles_custom_value_empty_list_and_provider_switch() {
    let host = FakeHost::new();
    host.set_models(
        "anthropic",
        vec![ModelOption {
            id: "claude-sonnet-4-6".to_owned(),
            label: Some("Claude Sonnet 4.6".to_owned()),
        }],
    );
    let ui = Ui::default();
    act(&host, &ui, ACTION_NEW, json!({}));
    let g = generation(&ui);
    assert!(!save(&host, &ui, &[("name", "custom")]));
    assert!(
        error_text(&host, &ui)
            .iter()
            .any(|e| e == "Enter the model's ID.")
    );
    assert!(act(
        &host,
        &ui,
        ACTION_MODEL,
        json!({ "generation": g, "value": "  claude-custom-9  " }),
    ));
    assert_eq!(ui.get().editor.unwrap().model, "claude-custom-9");
    assert!(error_text(&host, &ui).is_empty());
    let root = render(&host, &ui);
    let picker = find(&root, "id", &format!("profile-model-{g}-anthropic")).unwrap();
    assert_eq!(picker["label"], "claude-custom-9");
    assert!(texts(&root).iter().any(|t| t == "Not in the list"));
    assert!(act(
        &host,
        &ui,
        ACTION_PROVIDER,
        json!({ "generation": g, "provider": "anthropic" }),
    ));
    assert_eq!(ui.get().editor.unwrap().model, "claude-custom-9");
    assert!(act(
        &host,
        &ui,
        ACTION_PROVIDER,
        json!({ "generation": g, "provider": "openai" }),
    ));
    assert!(ui.get().editor.unwrap().model.is_empty());
    let root = render(&host, &ui);
    let picker = find(&root, "id", &format!("profile-model-{g}-openai")).unwrap();
    assert_eq!(picker["label"], "Choose a model");
    assert!(
        texts(&root)
            .iter()
            .any(|t| t == "No list from this provider; type the model ID")
    );
}

#[test]
fn antigravity_profile_keeps_manual_model_id_with_no_catalogue() {
    let host = FakeHost::new();
    host.set_account_providers(vec![test_provider(
        "antigravity",
        "Antigravity",
        Some("agent-cli"),
        vec![],
    )]);
    host.set_models("antigravity", vec![]);
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_NEW, json!({})));
    let g = generation(&ui);
    assert!(
        texts(&render(&host, &ui))
            .iter()
            .any(|t| t == "No list from this provider; type the model ID")
    );
    assert!(act(
        &host,
        &ui,
        ACTION_MODEL,
        json!({ "generation": g, "value": "gemini-4-neon" }),
    ));
    assert!(save(&host, &ui, &[("name", "neon")]));
    let resolved = call(&host, "resolve", json!({ "name": "neon" })).unwrap();
    assert_eq!(resolved["model_config"]["model"], "gemini-4-neon");
    let root = render(&host, &ui);
    let id = format!("profile-model-{}-antigravity", generation(&ui));
    assert_eq!(find(&root, "id", &id).unwrap()["label"], "gemini-4-neon");
}

fn find_matching<'a>(node: &'a Value, matches: &impl Fn(&Value) -> bool) -> Option<&'a Value> {
    if matches(node) {
        return Some(node);
    }
    match node {
        Value::Object(map) => map.values().find_map(|child| find_matching(child, matches)),
        Value::Array(items) => items.iter().find_map(|child| find_matching(child, matches)),
        _ => None,
    }
}

fn find_field_header<'a>(node: &'a Value, label: &str) -> Option<&'a Value> {
    find_matching(node, &|candidate| {
        candidate.get("type").and_then(Value::as_str) == Some("box")
            && candidate
                .get("children")
                .and_then(Value::as_array)
                .and_then(|children| children.first())
                .is_some_and(|first| {
                    first.get("value").and_then(Value::as_str) == Some(label)
                        && first.get("bold").and_then(Value::as_bool) == Some(true)
                })
    })
}

fn find_action_row<'a>(node: &'a Value, action_id: &str) -> Option<&'a Value> {
    find_matching(node, &|candidate| {
        candidate.get("type").and_then(Value::as_str) == Some("row")
            && candidate
                .get("children")
                .and_then(Value::as_array)
                .is_some_and(|children| {
                    children.iter().any(|child| {
                        child.get("action_id").and_then(Value::as_str) == Some(action_id)
                    })
                })
    })
}

#[test]
fn editor_layout_stacks_field_hints() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" })));
    let root = render(&host, &ui);
    for (label, hint) in [
        ("Description", "Optional"),
        ("Provider", "Runs on your Claude account"),
        ("Model", "No list from this provider; type the model ID"),
    ] {
        let header = find_field_header(&root, label).unwrap();
        assert_eq!(header["style"]["axis"], "vertical");
        assert_eq!(header["children"][1]["value"], hint);
    }
    assert!(act(&host, &ui, ACTION_NEW, json!({})));
    let new_root = render(&host, &ui);
    let name_header = find_field_header(&new_root, "Name").unwrap();
    assert_eq!(name_header["style"]["axis"], "vertical");
    assert_eq!(
        name_header["children"][1]["value"],
        "Letters, digits, '-', '_' or '.'"
    );
}

#[test]
fn editor_ratings_uses_two_column_grid() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" })));
    let g = generation(&ui);
    let root = render(&host, &ui);
    let grid = find(&root, "type", "grid").unwrap();
    assert_eq!(grid["columns"], 2);
    assert_eq!(grid["children"].as_array().unwrap().len(), 4);
    for kind in ["taste", "diagnostics", "intelligence", "cost"] {
        assert!(find(grid, "field_id", &field_id(kind, g)).is_some());
    }
}

#[test]
fn editor_footer_uses_wrapping_row_with_spacer_before_delete() {
    let host = FakeHost::new();
    seed(&host);
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "opus" })));
    let root = render(&host, &ui);
    let footer = find_action_row(&root, ACTION_SAVE).unwrap();
    let children = footer["children"].as_array().unwrap();
    assert_eq!(children.len(), 4);
    assert_eq!(children[0]["action_id"], ACTION_SAVE);
    assert_eq!(children[1]["action_id"], ACTION_CLOSE);
    assert_eq!(children[2]["type"], "spacer");
    assert_eq!(children[3]["action_id"], ACTION_DELETE_ASK);
    assert!(act(&host, &ui, ACTION_NEW, json!({})));
    let new_root = render(&host, &ui);
    let new_footer = find_action_row(&new_root, ACTION_SAVE).unwrap();
    assert_eq!(new_footer["children"].as_array().unwrap().len(), 2);
}

const NATIVE_CODEMODE_COPY: &str = "The model gets only code_exec and calls other tools from a script. Needs a supported Linux session box; the turn won't start when none is available.";
const CLI_CODEMODE_COPY: &str = "Dyna exposes only code_exec through the CLI bridge; scripts call the other Dyna tools. Needs a supported Linux session box; the turn won't start when none is available.";

fn test_provider(
    id: &str,
    name: &str,
    runtime_id: Option<&str>,
    capabilities: Vec<ProviderCapability>,
) -> AccountProvider {
    AccountProvider {
        id: id.to_owned(),
        name: name.to_owned(),
        icon: "sparkles".to_owned(),
        service: if runtime_id.is_some() {
            "mock.agent_cli".to_owned()
        } else {
            TEST_POOL_SERVICE.to_owned()
        },
        runtime_id: runtime_id.map(str::to_owned),
        auth_kind: AuthKind::SignIn,
        capabilities,
    }
}

fn assert_codemode_switch(root: &Value, expected_copy: Option<&str>, expected_checked: bool) {
    let toggle = find(root, "action_id", ACTION_CODEMODE_ONLY);
    let all = texts(root);
    match expected_copy {
        Some(copy) => {
            assert_eq!(toggle.unwrap()["checked"], expected_checked);
            assert!(all.iter().any(|t| t == copy));
        }
        None => assert!(toggle.is_none()),
    }
    for copy in [NATIVE_CODEMODE_COPY, CLI_CODEMODE_COPY] {
        if expected_copy != Some(copy) {
            assert!(!all.iter().any(|t| t == copy));
        }
    }
}

#[test]
fn codemode_switch_follows_provider_capability_and_copy() {
    use ProviderCapability::{CliCodemodeOnly, Preferred, QuotaHandoff, Usage};
    let host = FakeHost::new();
    host.set_account_providers(vec![
        test_provider("fake-native", "Fake Native", None, vec![Usage]),
        test_provider(
            "fake-acp-capable",
            "Fake Capable ACP",
            Some("agent-cli"),
            vec![Preferred, CliCodemodeOnly],
        ),
        test_provider(
            "fake-acp-unsupported",
            "Fake Unsupported ACP",
            Some("agent-cli"),
            vec![Preferred, QuotaHandoff],
        ),
        test_provider(
            "antigravity",
            "Antigravity",
            Some("agent-cli"),
            vec![Preferred],
        ),
    ]);
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_NEW, json!({})));
    let g = generation(&ui);
    assert_codemode_switch(&render(&host, &ui), Some(NATIVE_CODEMODE_COPY), true);

    let cases = [
        ("fake-acp-capable", Some(CLI_CODEMODE_COPY), true),
        ("fake-acp-unsupported", None, false),
        ("antigravity", None, false),
        ("fake-acp-capable", Some(CLI_CODEMODE_COPY), true),
    ];
    for (provider_id, expected_copy, expected_checked) in cases {
        let pick = json!({ "generation": g, "provider": provider_id });
        assert!(act(&host, &ui, ACTION_PROVIDER, pick));
        assert_eq!(ui.get().editor.unwrap().codemode_only, expected_checked);
        assert_codemode_switch(&render(&host, &ui), expected_copy, expected_checked);
    }
}

#[test]
fn acp_codemode_switch_defaults_off_toggles_and_saves() {
    let host = FakeHost::new();
    host.set_account_providers(vec![test_provider(
        "fake-acp-capable",
        "Fake Capable ACP",
        Some("agent-cli"),
        vec![ProviderCapability::CliCodemodeOnly],
    )]);
    create(&host, profile("acp", "fake-acp-capable", "fake-model"));
    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "acp" })));

    let root = render(&host, &ui);
    let toggle = find(&root, "action_id", ACTION_CODEMODE_ONLY).unwrap();
    assert_eq!(toggle["checked"], false);
    assert!(texts(&root).iter().any(|t| t == CLI_CODEMODE_COPY));

    assert!(act(
        &host,
        &ui,
        ACTION_CODEMODE_ONLY,
        toggle["payload"].clone()
    ));
    assert!(save(&host, &ui, &[("description", "narrow acp")]));
    let stored = call(&host, "get", json!({ "name": "acp" })).unwrap();
    assert_eq!(stored["profile"]["codemode_only"], true);

    let root = render(&host, &ui);
    let toggle = find(&root, "action_id", ACTION_CODEMODE_ONLY).unwrap();
    assert_eq!(toggle["checked"], true);
    assert_eq!(toggle["payload"]["checked"], false);

    assert!(act(
        &host,
        &ui,
        ACTION_CODEMODE_ONLY,
        toggle["payload"].clone()
    ));
    assert!(save(&host, &ui, &[("description", "ordinary acp")]));
    let stored = call(&host, "get", json!({ "name": "acp" })).unwrap();
    assert!(stored["profile"].get("codemode_only").is_none());
    let root = render(&host, &ui);
    let toggle = find(&root, "action_id", ACTION_CODEMODE_ONLY).unwrap();
    assert_eq!(toggle["checked"], false);
    assert_eq!(toggle["payload"]["checked"], true);
}
