#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use nacho_contracts::ui::UiSurface;
use nacho_host_local::SqliteStoragePlugin;
use nacho_kernel::{Kernel, Payload};
use nacho_ui_registry::UiRegistryNativePlugin;
use nacho_ui_shell::ShellNativePlugin;
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture, block_on, decode};
use crate::manifest::{ID, SERVICE, UI_SHELL};
use crate::native::DynaHomeNativePlugin;
use crate::shell::{PROVIDER_ID, SLOT_HOME_CARDS, SLOT_HOME_MAIN, SLOT_HOME_NOTICES, VIEW_HOME};

#[derive(Default)]
struct FakeHost {
    shell_calls: Mutex<Vec<(String, Value)>>,
    notices_slot: Mutex<Option<Vec<Value>>>,
    home_slot: Mutex<Option<Vec<Value>>>,
}

impl FakeHost {
    fn shell(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if method == "render_slot" {
            let slot = input["slot"].as_str().unwrap_or_default();
            let nodes = if slot == SLOT_HOME_NOTICES {
                self.notices_slot.lock().unwrap_or_else(|e| e.into_inner())
            } else if slot == SLOT_HOME_CARDS {
                self.home_slot.lock().unwrap_or_else(|e| e.into_inner())
            } else {
                return Err(HostError::new("render_failed", "no providers"));
            };
            return nodes
                .as_ref()
                .map(|nodes| json!({ "nodes": nodes }))
                .ok_or_else(|| HostError::new("render_failed", "no providers"));
        }
        self.shell_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((method.to_owned(), input));
        Ok(Value::Null)
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (UI_SHELL, m) => self.shell(m, input),
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }
}

fn render_home(host: &FakeHost) -> String {
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let surface: UiSurface = decode(
        block_on(api::dispatch(host, meta, json!({ "slot": SLOT_HOME_MAIN }))).unwrap(),
    )
    .unwrap();
    serde_json::to_string(&surface).unwrap()
}

#[test]
fn mount_and_unmount_manage_home_view_and_provider() {
    let host = FakeHost::default();
    block_on(crate::shell::mount(&host));
    let calls = host.shell_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "register_view");
    assert_eq!(calls[0].1["id"], VIEW_HOME);
    assert_eq!(calls[0].1["slot"], SLOT_HOME_MAIN);
    assert_eq!(calls[0].1["order"], 0);
    assert_eq!(calls[1].0, "register_slot_provider");
    assert_eq!(calls[1].1["id"], PROVIDER_ID);
    assert_eq!(calls[1].1["slot"], SLOT_HOME_MAIN);
    assert_eq!(calls[1].1["priority"], 10);

    block_on(crate::shell::unmount(&host));
    let calls = host.shell_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].0, "unregister_plugin");
    assert_eq!(calls[2].1["plugin_id"], ID);
}

#[test]
fn standalone_render_shows_empty_state_card_when_no_slot_cards_exist() {
    let host = FakeHost::default();
    let rendered = render_home(&host);
    assert!(rendered.contains("Home"));
    assert!(rendered.contains("Overview of your workspace."));
    assert!(rendered.contains("Nothing on Home yet"));
    assert!(rendered.contains("Cards from installed plugins will appear here."));
}

#[test]
fn render_places_notice_slot_above_cards_and_hides_empty_state() {
    let host = FakeHost::default();
    *host.notices_slot.lock().unwrap() = Some(vec![
        json!({ "type": "text", "value": "Paused work notice", "tone": "default", "bold": false }),
    ]);
    *host.home_slot.lock().unwrap() = Some(vec![
        json!({ "type": "text", "value": "Usage card", "tone": "default", "bold": false }),
        json!({ "type": "text", "value": "Machines card", "tone": "default", "bold": false }),
    ]);
    let rendered = render_home(&host);
    let notice = rendered.find("Paused work notice").unwrap();
    let usage = rendered.find("Usage card").unwrap();
    let machines = rendered.find("Machines card").unwrap();
    assert!(notice < usage);
    assert!(usage < machines);
    assert!(!rendered.contains("Nothing on Home yet"));
}

#[test]
fn render_keeps_notice_above_empty_state_when_no_home_cards_exist() {
    let host = FakeHost::default();
    *host.notices_slot.lock().unwrap() = Some(vec![
        json!({ "type": "text", "value": "Paused work notice", "tone": "default", "bold": false }),
    ]);
    let rendered = render_home(&host);
    let notice = rendered.find("Paused work notice").unwrap();
    let empty = rendered.find("Nothing on Home yet").unwrap();
    assert!(notice < empty);
}

#[test]
fn unknown_slot_errors() {
    let host = FakeHost::default();
    let meta = CallMeta {
        service: SERVICE,
        method: "render_ui",
    };
    let err = block_on(api::dispatch(&host, meta, json!({ "slot": "nope" }))).unwrap_err();
    assert_eq!(err.code, "unknown_slot");
}

async fn boot_standalone_home() -> Kernel {
    let kernel = Kernel::new();
    let storage = SqliteStoragePlugin::in_memory().unwrap();
    kernel
        .register_plugin(Arc::new(storage), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(UiRegistryNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(ShellNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(DynaHomeNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    kernel
}

#[tokio::test]
async fn standalone_home_with_shell_boots_and_renders_empty_home() {
    let kernel = boot_standalone_home().await;

    let ext: Value = kernel
        .call_service(UI_SHELL, "list_extensions", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(ext["views"].as_array().unwrap().iter().any(|v| v["id"] == VIEW_HOME));
    assert!(
        ext["slot_providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == PROVIDER_ID && p["slot"] == SLOT_HOME_MAIN)
    );

    let rendered: Value = kernel
        .call_service(
            UI_SHELL,
            "render_slot",
            Payload::json(&json!({ "slot": SLOT_HOME_MAIN })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let text = rendered.to_string();
    assert!(text.contains("Home"));
    assert!(text.contains("Nothing on Home yet"));
}
