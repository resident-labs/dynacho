use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use serde_json::{Value, json};

use crate::api::{self, AppState};
use crate::home_card;
use crate::manifest::{ID, SERVICE};
use crate::settings::{
    ACTION_ADD_OPEN, ACTION_ADD_SUBMIT, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_SET_PRESET,
    ACTION_TOGGLE, SLOT_SETTINGS, field_id,
};
use crate::tests::{MockHost, collect_text};

const NOW: i64 = 1_791_291_600;

async fn action(host: &MockHost, state: &AppState, action_id: &str, payload: Value) -> UiActionRes {
    let out = api::dispatch(
        host,
        state,
        SERVICE,
        "ui_action",
        serde_json::to_value(UiActionReq {
            surface_id: "dyna.model-usage.settings".to_owned(),
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            action_id: action_id.to_owned(),
            payload,
        })
        .unwrap(),
    )
    .await
    .unwrap();
    serde_json::from_value(out).unwrap()
}

async fn render_settings(host: &MockHost, state: &AppState) -> Vec<String> {
    let surface: UiSurface = serde_json::from_value(
        api::dispatch(
            host,
            state,
            SERVICE,
            "render_ui",
            json!({ "slot": SLOT_SETTINGS }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let mut texts = Vec::new();
    collect_text(&surface.root, &mut texts);
    texts
}

#[tokio::test]
async fn mount_registers_settings_section_and_home_empty_copy_mentions_settings() {
    let host = MockHost::new(NOW);
    let state = AppState::default();
    api::mount(&host).await.unwrap();

    let calls = host.shell_calls.lock().unwrap().clone();
    assert!(calls.iter().any(|(m, v)| {
        m == "register_settings_section" && v["id"] == "usage" && v["slot"] == SLOT_SETTINGS
    }));
    assert!(
        calls
            .iter()
            .any(|(m, v)| m == "register_slot_provider" && v["slot"] == SLOT_SETTINGS)
    );

    let home: UiSurface = serde_json::from_value(
        api::dispatch(
            &host,
            &state,
            SERVICE,
            "render_ui",
            json!({ "slot": home_card::SLOT_HOME }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let mut texts = Vec::new();
    collect_text(&home.root, &mut texts);
    assert!(texts.iter().any(|t| {
        t.contains("Settings > Accounts")
            && t.contains("Settings > Usage")
            && t.contains("Mistral Vibe")
    }));
}

#[tokio::test]
async fn settings_ui_adds_validates_toggles_and_removes_manual_source() {
    let host = MockHost::new(NOW);
    let state = AppState::default();

    let _ = api::dispatch(
        &host,
        &state,
        SERVICE,
        "add_source",
        json!({
            "id": "account:openai:acc_1",
            "label": "Codex 1",
            "kind": "codex",
            "token": "tok-codex"
        }),
    )
    .await
    .unwrap();

    let res = action(&host, &state, ACTION_SET_PRESET, json!({ "preset": "manual" })).await;
    assert!(res.ok);

    let open = action(
        &host,
        &state,
        ACTION_ADD_OPEN,
        json!({ "kind": "mistral_vibe" }),
    )
    .await;
    assert!(open.ok);

    let missing_key = action(&host, &state, ACTION_ADD_SUBMIT, json!({ "fields": {} })).await;
    assert!(!missing_key.ok);

    let generation = state.ui.get().generation;
    let added = action(
        &host,
        &state,
        ACTION_ADD_SUBMIT,
        json!({
            "fields": {
                field_id(generation, "label"): "Work Vibe",
                field_id(generation, "secret"): "mistral-key-123"
            }
        }),
    )
    .await;
    assert!(added.ok, "{:?}", added.message);

    let texts = render_settings(&host, &state).await;
    assert!(texts.iter().any(|t| t == "CONNECTED ACCOUNTS · 1"));
    assert!(texts.iter().any(|t| t == "Auto-synced"));
    assert!(texts.iter().any(|t| t == "STANDALONE SOURCES · 1"));
    assert!(texts.iter().any(|t| t == "Work Vibe"));
    assert!(
        texts
            .iter()
            .any(|t| t == "Automatic polling paused; refresh on demand")
    );

    let deny_rm_account = action(
        &host,
        &state,
        ACTION_REMOVE_ASK,
        json!({ "id": "account:openai:acc_1" }),
    )
    .await;
    assert!(!deny_rm_account.ok);

    let listed = api::dispatch(&host, &state, SERVICE, "list_sources", json!({}))
        .await
        .unwrap();
    let manual_id = listed["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["label"] == "Work Vibe")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let toggled = action(&host, &state, ACTION_TOGGLE, json!({ "id": manual_id })).await;
    assert!(toggled.ok);
    let paused_texts = render_settings(&host, &state).await;
    assert!(paused_texts.iter().any(|t| t == "Paused"));

    let ask = action(&host, &state, ACTION_REMOVE_ASK, json!({ "id": manual_id })).await;
    assert!(ask.ok);
    let removed = action(&host, &state, ACTION_REMOVE, json!({})).await;
    assert!(removed.ok);
    let after_texts = render_settings(&host, &state).await;
    assert!(after_texts.iter().any(|t| t == "No standalone sources added"));
}

#[tokio::test]
async fn settings_ui_routes_cursor_api_key_vs_jwt_token() {
    let host = MockHost::new(NOW);
    let state = AppState::default();

    let _ = action(&host, &state, ACTION_ADD_OPEN, json!({ "kind": "cursor" })).await;
    let g1 = state.ui.get().generation;
    let res = action(
        &host,
        &state,
        ACTION_ADD_SUBMIT,
        json!({
            "fields": {
                field_id(g1, "label"): "Cursor Key",
                field_id(g1, "secret"): "key_abc123"
            }
        }),
    )
    .await;
    assert!(res.ok);
    let stored_key = host
        .kv
        .lock()
        .unwrap()
        .get("dyna.model_usage:source:cursor-cursor-key")
        .cloned()
        .unwrap();
    assert_eq!(stored_key["api_key"], "key_abc123");
    assert!(stored_key.get("token").is_none());

    let _ = action(&host, &state, ACTION_ADD_OPEN, json!({ "kind": "cursor" })).await;
    let g2 = state.ui.get().generation;
    let res = action(
        &host,
        &state,
        ACTION_ADD_SUBMIT,
        json!({
            "fields": {
                field_id(g2, "label"): "Cursor Jwt",
                field_id(g2, "secret"): "header.payload.sig"
            }
        }),
    )
    .await;
    assert!(res.ok);
    let stored_jwt = host
        .kv
        .lock()
        .unwrap()
        .get("dyna.model_usage:source:cursor-cursor-jwt")
        .cloned()
        .unwrap();
    assert_eq!(stored_jwt["token"], "header.payload.sig");
    assert!(stored_jwt.get("api_key").is_none());
}
