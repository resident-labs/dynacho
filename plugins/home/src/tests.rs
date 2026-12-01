#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use nacho_host_local::SqliteStoragePlugin;
use nacho_kernel::{Kernel, Payload};
use nacho_ui_registry::UiRegistryNativePlugin;
use nacho_ui_shell::ShellNativePlugin;
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{ID, SERVICE, UI_SHELL};
use crate::native::DynaHomeNativePlugin;
use crate::shell::{PROVIDER_ID, SLOT_HOME_CARDS, SLOT_HOME_MAIN, VIEW_HOME};

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    shell_calls: Mutex<Vec<(String, Value)>>,
    home_slot: Mutex<Option<Vec<Value>>>,
    events: Mutex<Vec<(String, Value)>>,
}

impl FakeHost {
    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((req.namespace, req.key), req.value);
        Ok(json!({ "ok": true }))
    }

    fn shell(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if method == "render_slot" && input["slot"] == SLOT_HOME_CARDS {
            let nodes = self.home_slot.lock().unwrap_or_else(|e| e.into_inner());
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
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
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

fn action_req(action_id: &str, payload: Value) -> Value {
    encode(&UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    })
    .unwrap()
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
fn render_with_slot_cards_shows_cards_and_hides_empty_state() {
    let host = FakeHost::default();
    *host.home_slot.lock().unwrap() = Some(vec![
        json!({ "type": "text", "value": "Rooms card", "tone": "default", "bold": false }),
        json!({ "type": "text", "value": "Machines card", "tone": "default", "bold": false }),
    ]);
    let rendered = render_home(&host);
    let rooms = rendered.find("Rooms card").unwrap();
    let machines = rendered.find("Machines card").unwrap();
    assert!(rooms < machines);
    assert!(!rendered.contains("Nothing on Home yet"));
}

#[test]
fn set_notice_and_dismiss_update_banner_and_emit_ui_updated() {
    let host = FakeHost::default();
    let set_meta = CallMeta {
        service: SERVICE,
        method: "set_notice",
    };
    let set_res = block_on(api::dispatch(
        &host,
        set_meta,
        json!({ "text": "Paused work. It's in Settings > Rooms." }),
    ))
    .unwrap();
    assert_eq!(set_res["ok"], json!(true));
    let rendered = render_home(&host);
    assert!(rendered.contains("Paused work. It's in Settings > Rooms."));
    assert!(rendered.contains("home.dismiss_notice"));

    let act_meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    let res: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            act_meta,
            action_req("home.dismiss_notice", Value::Null),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    let rendered = render_home(&host);
    assert!(!rendered.contains("Paused work."));
    assert!(!rendered.contains("home.dismiss_notice"));

    let events = host.events.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|(topic, _)| topic == topics::UI_UPDATED));

    block_on(api::dispatch(&host, set_meta, json!({ "text": "" }))).unwrap();
    assert_eq!(host.events.lock().unwrap().len(), 2);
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

    kernel
        .call_service(
            SERVICE,
            "set_notice",
            Payload::json(&json!({ "text": "Hello from standalone Home" })).unwrap(),
        )
        .await
        .unwrap();
    let with_notice: Value = kernel
        .call_service(
            UI_SHELL,
            "render_slot",
            Payload::json(&json!({ "slot": SLOT_HOME_MAIN })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(with_notice.to_string().contains("Hello from standalone Home"));
}
