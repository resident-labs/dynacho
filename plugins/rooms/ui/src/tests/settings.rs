use super::*;

use nacho_contracts::ui::UiSurface;

fn render_settings(host: &FakeHost) -> String {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let surface: UiSurface = decode(
        block_on(api::dispatch(
            host,
            meta,
            json!({ "slot": crate::shell::SLOT_SETTINGS }),
        ))
        .unwrap(),
    )
    .unwrap();
    serde_json::to_string(&surface).unwrap()
}

pub(super) fn seed_accounts(host: &FakeHost) {
    *host.settings_sections.lock().unwrap() = vec![json!({
        "id": "accounts",
        "plugin_id": "dyna.model-pool",
        "label": "Accounts",
        "icon": "key-round",
        "slot": "settings:dyna-model-pool",
    })];
    *host.settings_slot.lock().unwrap() = Some(vec![
        json!({ "type": "text", "value": "Accounts page", "tone": "default", "bold": false }),
    ]);
}

#[test]
fn settings_opens_on_accounts_and_lists_only_registered_sections_and_appearance() {
    let host = FakeHost::default();
    seed_accounts(&host);
    let rendered = render_settings(&host);
    assert!(rendered.contains("Accounts page"));
    assert!(rendered.contains("settings-tab-accounts"));
    assert!(rendered.contains("settings-tab-appearance"));
    for absent in ["settings-tab-models", "settings-tab-runtimes", "settings-tab-workspaces", "settings-tab-permissions"] {
        assert!(!rendered.contains(absent), "{absent}");
    }
    let accounts = rendered.find("settings-tab-accounts").unwrap();
    let appearance = rendered.find("settings-tab-appearance").unwrap();
    assert!(appearance < accounts);
    assert!(rendered.contains("\"action_id\":\"back\""));
    assert!(!rendered.contains("window_controls"));
}

#[test]
fn choosing_a_tab_stores_it_and_opens_the_settings_view() {
    let host = FakeHost::default();
    seed_accounts(&host);
    let res: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            CallMeta {
                service: SERVICE,
                method: "ui_action",
            },
            action_req("ui.set_settings_tab", json!({ "tab": "appearance" })),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    let calls = host.shell_calls.lock().unwrap().clone();
    assert!(calls.iter().any(|(_, input)| input["payload"]["view"] == "dyna.settings"));
    let rendered = render_settings(&host);
    assert!(rendered.contains("Appearance & Window"));
    assert!(rendered.contains("toggle_mode"));
    assert!(!rendered.contains("Accounts page"));
}

#[test]
fn without_registered_sections_settings_shows_appearance() {
    let host = FakeHost::default();
    let rendered = render_settings(&host);
    assert!(rendered.contains("Appearance & Window"));
    assert!(rendered.contains("set_system_titlebar"));
}
