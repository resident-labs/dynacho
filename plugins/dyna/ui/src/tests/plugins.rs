use super::*;

use nacho_contracts::ui::UiSurface;

use crate::plugins::model::CatalogState;

fn render_plugins(host: &FakeHost) -> String {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let surface: UiSurface = decode(
        block_on(api::dispatch(
            host,
            meta,
            json!({ "slot": crate::shell::SLOT_PLUGINS }),
        ))
        .unwrap(),
    )
    .unwrap();
    serde_json::to_string(&surface).unwrap()
}

fn dispatch_action(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    decode(block_on(api::dispatch(host, meta, action_req(action_id, payload))).unwrap()).unwrap()
}

fn sample_kernel_status() -> Value {
    json!({
        "plugins": [
            {
                "id": "dyna.ui",
                "version": "0.1.0",
                "provides": ["service.dyna_ui"],
                "requires": ["service.storage", "service.ui.shell"],
                "state": "Active"
            },
            {
                "id": "dyna.runtime-incus",
                "version": "0.2.0",
                "provides": ["service.runtime.incus"],
                "requires": ["service.runtimes"],
                "state": "Active"
            },
            {
                "id": "nacho.theme.solarized",
                "version": "1.0.0",
                "provides": ["service.ui.theme"],
                "requires": [],
                "state": "Disabled"
            },
            {
                "id": "example.pending",
                "version": "0.3.0",
                "provides": [],
                "requires": ["service.missing"],
                "state": { "Pending": { "missing": ["service.missing"] } }
            },
            {
                "id": "example.broken",
                "version": "0.4.0",
                "provides": [],
                "requires": [],
                "state": { "Failed": "init failed" }
            }
        ]
    })
}

fn sample_catalog() -> Value {
    json!({
        "plugins": [
            {
                "id": "dyna.ui",
                "name": "Dyna UI",
                "version": "0.1.0",
                "summary": "App frame and rail.",
                "category": "ui",
                "source_url": "https://repo.nachoapp.dev/plugins/dyna.ui"
            },
            {
                "id": "dyna.runtime-incus",
                "name": "Incus Runtime",
                "version": "0.3.0",
                "summary": "Linux containers and VMs.",
                "category": "runtimes",
                "source_url": "https://repo.nachoapp.dev/plugins/dyna.runtime-incus"
            },
            {
                "id": "nacho.theme.nord",
                "name": "Nord Theme",
                "version": "1.2.0",
                "summary": "Arctic palette for Nacho.",
                "category": "themes",
                "source_url": "https://repo.nachoapp.dev/plugins/nacho.theme.nord"
            }
        ],
        "bundles": [
            {
                "id": "bundle.starter",
                "name": "Starter Pack",
                "version": "1.0.0",
                "summary": "Core workspace bundle.",
                "category": "ui",
                "source_url": "https://repo.nachoapp.dev/bundles/starter",
                "plugins": ["dyna.ui", "nacho.theme.nord"]
            }
        ]
    })
}

#[test]
fn installed_tab_renders_kernel_status_readonly_and_filters() {
    let host = FakeHost::default();
    *host.kernel_status.lock().unwrap() = Some(sample_kernel_status());

    let rendered = render_plugins(&host);
    assert!(rendered.contains("2 / 5 active"));
    assert!(rendered.contains("Installed (5)"));
    assert!(rendered.contains("dyna.ui"));
    assert!(rendered.contains("dyna.runtime-incus"));
    assert!(rendered.contains("Waiting for: service.missing"));
    assert!(rendered.contains("Error: init failed"));
    for forbidden in [
        "ui.plugins.refresh",
        "toggle_plugin",
        "unload_plugin",
        "load_plugin_file",
        "install_repo_plugin",
        "revert_plugin",
        "Repositories",
        "Sign in",
    ] {
        assert!(!rendered.contains(forbidden), "{forbidden}");
    }
    assert_eq!(*host.marketplace_calls.lock().unwrap(), 0);

    let res = dispatch_action(&host, "ui.plugins.set_filter", json!({ "filter": "active" }));
    assert!(res.ok);
    let active_only = render_plugins(&host);
    assert!(active_only.contains("dyna.ui"));
    assert!(!active_only.contains("example.broken"));

    let res = dispatch_action(&host, "ui.plugins.set_search", json!({ "value": "incus" }));
    assert!(res.ok);
    let searched = render_plugins(&host);
    assert!(searched.contains("dyna.runtime-incus"));
    assert!(!searched.contains("dyna.ui"));
}

#[test]
fn installed_tab_shows_honest_empty_and_error_states() {
    let host = FakeHost::default();
    let empty = render_plugins(&host);
    assert!(empty.contains("No plugins are currently loaded in the kernel."));

    host.failing
        .lock()
        .unwrap()
        .insert("kernel_status".to_owned(), "kernel unavailable".to_owned());
    let errored = render_plugins(&host);
    assert!(errored.contains("Status unavailable"));
    assert!(errored.contains("Unable to read installed plugins"));
    assert!(errored.contains("kernel unavailable"));
}

#[test]
fn browse_tab_never_fetches_on_render_and_refreshes_on_request() {
    let host = FakeHost::default();
    *host.kernel_status.lock().unwrap() = Some(sample_kernel_status());
    *host.marketplace.lock().unwrap() = Some(sample_catalog());

    assert!(dispatch_action(&host, "ui.plugins.set_tab", json!({ "tab": "browse" })).ok);
    let before = render_plugins(&host);
    assert!(before.contains("Official catalog not loaded yet"));
    assert!(before.contains("Refresh catalog"));
    assert_eq!(before.matches("ui.plugins.refresh").count(), 1);
    assert_eq!(*host.marketplace_calls.lock().unwrap(), 0);

    let res = dispatch_action(&host, "ui.plugins.refresh", Value::Null);
    assert!(res.ok);
    assert_eq!(*host.marketplace_calls.lock().unwrap(), 1);

    let after = render_plugins(&host);
    assert!(after.contains("Browse (3)"));
    assert_eq!(after.matches("ui.plugins.refresh").count(), 1);
    assert!(after.contains("Starter Pack"));
    assert!(after.contains("1/2 installed"));
    assert!(after.contains("Dyna UI"));
    assert!(after.contains("Installed v0.2.0"));
    assert!(after.contains("Nord Theme"));
    for forbidden in [
        "install_repo_plugin",
        "install_repo_bundle",
        "remove_repo_bundle",
        "update_all_plugins",
        "add_plugin_repo",
        "start_plugin_repo_auth",
        "Repositories",
    ] {
        assert!(!after.contains(forbidden), "{forbidden}");
    }

    assert!(dispatch_action(&host, "ui.plugins.set_category", json!({ "category": "themes" })).ok);
    let themes = render_plugins(&host);
    assert!(themes.contains("Nord Theme"));
    assert!(!themes.contains("Incus Runtime"));
    assert!(!themes.contains("Starter Pack"));
}

#[test]
fn browse_tab_renders_empty_and_error_states_honestly() {
    let host = FakeHost::default();
    assert!(dispatch_action(&host, "ui.plugins.set_tab", json!({ "tab": "browse" })).ok);

    let empty_res = dispatch_action(&host, "ui.plugins.refresh", Value::Null);
    assert!(empty_res.ok);
    let empty = render_plugins(&host);
    assert!(empty.contains("No plugins in the official catalog"));
    assert_eq!(empty.matches("ui.plugins.refresh").count(), 1);

    host.failing.lock().unwrap().insert(
        "marketplace_refresh".to_owned(),
        "signature verification failed".to_owned(),
    );
    let fail_after_empty = dispatch_action(&host, "ui.plugins.refresh", Value::Null);
    assert!(!fail_after_empty.ok);
    let with_cached = render_plugins(&host);
    assert!(with_cached.contains("Refresh failed (showing last verified catalog)"));
    assert!(with_cached.contains("signature verification failed"));
    assert_eq!(with_cached.matches("ui.plugins.refresh").count(), 1);

    block_on(store::put(&host, "plugins_catalog", &CatalogState::NotLoaded)).unwrap();
    let fail_fresh = dispatch_action(&host, "ui.plugins.refresh", Value::Null);
    assert!(!fail_fresh.ok);
    let errored = render_plugins(&host);
    assert!(errored.contains("Failed to load official catalog"));
    assert!(errored.contains("Retry refresh"));
    assert_eq!(errored.matches("ui.plugins.refresh").count(), 1);
}

#[test]
fn refresh_recovers_from_malformed_cached_catalog_value() {
    let host = FakeHost::default();
    *host.marketplace.lock().unwrap() = Some(sample_catalog());
    block_on(store::put(
        &host,
        "plugins_catalog",
        &json!({ "state": "obsolete", "unexpected": 42 }),
    ))
    .unwrap();
    assert!(dispatch_action(&host, "ui.plugins.set_tab", json!({ "tab": "browse" })).ok);
    assert!(dispatch_action(&host, "ui.plugins.refresh", Value::Null).ok);

    let rendered = render_plugins(&host);
    assert!(rendered.contains("Browse (3)"));
    assert!(rendered.contains("Nord Theme"));
}

#[test]
fn last_verified_snapshot_survives_failed_terminal_write_with_refresh_available() {
    let host = FakeHost::default();
    *host.kernel_status.lock().unwrap() = Some(sample_kernel_status());
    *host.marketplace.lock().unwrap() = Some(sample_catalog());
    assert!(dispatch_action(&host, "ui.plugins.set_tab", json!({ "tab": "browse" })).ok);
    assert!(dispatch_action(&host, "ui.plugins.refresh", Value::Null).ok);

    host.failing
        .lock()
        .unwrap()
        .insert("kv_put".to_owned(), "disk full".to_owned());
    let meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    let err = block_on(api::dispatch(
        &host,
        meta,
        action_req("ui.plugins.refresh", Value::Null),
    ))
    .unwrap_err();
    assert_eq!(err.code, "storage_error");
    host.failing.lock().unwrap().remove("kv_put");

    let rendered = render_plugins(&host);
    assert!(rendered.contains("Browse (3)"));
    assert!(rendered.contains("Starter Pack"));
    assert!(rendered.contains("Nord Theme"));
    assert!(rendered.contains("marketplace-refresh"));
    assert!(!rendered.contains("\"disabled\":true"));
}

#[test]
fn refresh_propagates_storage_read_failure_without_overwriting_snapshot() {
    let host = FakeHost::default();
    *host.marketplace.lock().unwrap() = Some(sample_catalog());
    assert!(dispatch_action(&host, "ui.plugins.set_tab", json!({ "tab": "browse" })).ok);
    assert!(dispatch_action(&host, "ui.plugins.refresh", Value::Null).ok);

    host.failing
        .lock()
        .unwrap()
        .insert("kv_get".to_owned(), "storage read failed".to_owned());
    let meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    let err = block_on(api::dispatch(
        &host,
        meta,
        action_req("ui.plugins.refresh", Value::Null),
    ))
    .unwrap_err();
    assert_eq!(err.code, "storage_error");
    assert_eq!(*host.marketplace_calls.lock().unwrap(), 1);
    host.failing.lock().unwrap().remove("kv_get");

    let rendered = render_plugins(&host);
    assert!(rendered.contains("Browse (3)"));
    assert!(rendered.contains("Nord Theme"));
}

#[test]
fn forged_write_actions_and_repos_tab_are_rejected() {
    let host = FakeHost::default();
    for forged in [
        "install_repo_plugin",
        "install_repo_bundle",
        "remove_repo_bundle",
        "toggle_plugin",
        "unload_plugin",
        "load_plugin_file",
        "add_plugin_repo",
        "start_plugin_repo_auth",
    ] {
        let res = dispatch_action(&host, forged, json!({ "plugin_id": "dyna.ui" }));
        assert!(!res.ok, "{forged}");
        assert!(res.message.unwrap().contains("unknown action"));
    }

    let tab_res = dispatch_action(&host, "ui.plugins.set_tab", json!({ "tab": "repos" }));
    assert!(tab_res.ok);
    assert_eq!(tab_res.data["tab"], "installed");
}
