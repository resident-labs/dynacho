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
    assert!(rendered.contains("settings-tab-runtimes"));
    for absent in ["settings-tab-models", "settings-tab-workspaces", "settings-tab-permissions"] {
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

fn sample_runtimes() -> Value {
    json!({
        "default_runtime_id": "local",
        "runtimes": [
            {
                "id": "local", "plugin_id": "nacho.runtime.local",
                "service": "service.runtime.local", "label": "This machine",
                "icon": "laptop", "description": "Direct execution",
                "priority": 0, "readiness": "ready"
            },
            {
                "id": "cloudflare", "plugin_id": "nacho.runtime.cloudflare",
                "service": "service.runtime.cloudflare", "label": "Cloudflare",
                "icon": "cloud", "description": "Serverless sandbox",
                "priority": 100, "readiness": "needs_auth",
                "status_detail": "Sign in to Cloudflare",
                "connect_action": "preview_deploy", "connect_label": "Connect Cloudflare",
                "disconnect_action": "sign_out",
                "deploy_plan": {
                    "title": "Deploy Cloudflare Worker",
                    "summary": "Creates worker + sandbox DO",
                    "resources": [{
                        "kind": "Worker", "name": "nacho-sandbox",
                        "spec": "Durable Object", "cost_estimate": "$0/mo idle"
                    }],
                    "cost_notes": ["Scale to zero when idle"],
                    "confirm_action": "confirm_deploy", "confirm_label": "Deploy",
                    "cancel_action": "cancel_deploy"
                }
            },
            {
                "id": "boat", "plugin_id": "dyna.runtime-boat",
                "service": "service.runtime.boat", "label": "boat.dev",
                "icon": "cloud", "description": "Persistent Ubuntu VMs",
                "priority": 60, "readiness": "ready",
                "status_detail": "Connected (default)", "disconnect_action": "disconnect",
                "inventory": {
                    "runtime_id": "boat", "endpoint": "https://boat.dev/api/v1",
                    "active_instances": 1, "standby_instances": 2, "total_instances": 3,
                    "sleep_all_action": "sleep_all"
                }
            },
            {
                "id": "agent-cli", "plugin_id": "dyna.acp-agent",
                "service": "service.dyna_agent_cli", "label": "Agent CLI",
                "icon": "terminal", "description": "Internal ACP turn bridge",
                "priority": 10, "readiness": "ready"
            }
        ]
    })
}

#[test]
fn runtimes_tab_renders_registered_runtimes_plans_and_inventory() {
    let host = FakeHost::default();
    *host.runtimes.lock().unwrap() = Some(sample_runtimes());
    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            CallMeta {
                service: SERVICE,
                method: "ui_action",
            },
            action_req("ui.set_settings_tab", json!({ "tab": "runtimes" })),
        ))
        .unwrap(),
    )
    .unwrap();
    let rendered = render_settings(&host);
    assert!(rendered.contains("Execution Runtimes"));
    assert!(rendered.contains("This machine"));
    assert!(rendered.contains("Cloudflare"));
    assert!(rendered.contains("Deploy Cloudflare Worker"));
    assert!(rendered.contains("runtime-confirm-deploy-cloudflare"));
    assert!(rendered.contains("boat.dev"));
    assert!(rendered.contains("1 active"));
    assert!(rendered.contains("runtime-sleep-all-boat"));
    assert!(rendered.contains("runtime-default-boat"));
    assert!(rendered.contains("runtime-disconnect-boat"));
    assert!(!rendered.contains("Agent CLI"));
    assert!(!rendered.contains("agent-cli"));
}

#[test]
fn set_default_runtime_action_forwards_to_service_runtimes() {
    let host = FakeHost::default();
    let res: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            CallMeta {
                service: SERVICE,
                method: "ui_action",
            },
            action_req("ui.set_default_runtime", json!({ "runtime_id": "sandbox-router" })),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    let calls = host.owner_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "service.runtimes.set_default");
    assert_eq!(calls[0].1["runtime_id"], "sandbox-router");
    let events = host.events.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, topics::UI_UPDATED);
}

#[test]
fn runtimes_tab_renders_auth_prompt_panel_and_badge() {
    let host = FakeHost::default();
    *host.runtimes.lock().unwrap() = Some(json!({
        "default_runtime_id": "local",
        "runtimes": [{
            "id": "cloudflare", "plugin_id": "nacho.runtime.cloudflare",
            "service": "service.runtime.cloudflare", "label": "Cloudflare",
            "icon": "cloud", "description": "Serverless sandbox",
            "priority": 100, "readiness": "needs_auth",
            "status_detail": "Waiting for Cloudflare sign-in",
            "auth_prompt": {
                "title": "Sign in to Cloudflare",
                "instructions": "Open the link, sign in, then paste the redirect URL.",
                "auth_url": "https://dash.cloudflare.com/oauth2/auth?client_id=test",
                "callback_placeholder": "Paste http://localhost:8976/oauth/callback?...",
                "submit_action": "complete_sign_in",
                "submit_label": "Complete sign-in",
                "cancel_action": "cancel_sign_in",
                "error": "Paste the full redirect URL"
            }
        }]
    }));
    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            CallMeta {
                service: SERVICE,
                method: "ui_action",
            },
            action_req("ui.set_settings_tab", json!({ "tab": "runtimes" })),
        ))
        .unwrap(),
    )
    .unwrap();
    let rendered = render_settings(&host);
    assert!(rendered.contains("Waiting for sign-in"));
    assert!(rendered.contains("Sign in to Cloudflare"));
    assert!(rendered.contains("[Open sign-in page](<https://dash.cloudflare.com/oauth2/auth?client_id=test>)"));
    assert!(rendered.contains("runtime-auth-copy-cloudflare"));
    assert!(rendered.contains("runtime-auth-callback-cloudflare"));
    assert!(rendered.contains("runtime-auth-submit-cloudflare"));
    assert!(rendered.contains("runtime-auth-cancel-cloudflare"));
    assert!(rendered.contains("Paste the full redirect URL"));
}
