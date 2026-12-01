#![forbid(unsafe_code)]

mod support;

use std::sync::{Arc, Mutex};
use dyna_ops_plugin::DynaOpsNativePlugin;
use dyna_rooms_plugin::DynaRoomsNativePlugin;
use dyna_ui_plugin::DynaUiNativePlugin;
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use support::*;

const SERVICE_UI_SHELL: &str = "service.ui.shell";
const SERVICE_UI_REGISTRY_PROXY: &str = "service.test_ui_registry";
const SERVICE_UI_SHELL_PROXY: &str = "service.test_ui_shell";

#[derive(Default)]
struct TestUiRegistryPlugin {
    ctx: Mutex<Option<Context>>,
    providers: Mutex<Vec<Value>>,
}

struct TestUiShellPlugin {
    ctx: Mutex<Option<Context>>,
    providers: Arc<TestUiRegistryPlugin>,
}

impl PluginInstance for TestUiRegistryPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.ui-registry".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::UI.to_owned(), SERVICE_UI_REGISTRY_PROXY.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::UI)?;
            let _ = ctx.provide_service(SERVICE_UI_REGISTRY_PROXY)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service == services::UI {
                if method == "register_provider" {
                    let req: Value = input.parse_json()?;
                    self.providers.lock().unwrap_or_else(|e| e.into_inner()).push(req);
                }
                return Ok(Payload::empty());
            }
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "ui registry stub not mounted"))?;
            let req: Value = input.parse_json()?;
            let target = req["service"].as_str().unwrap_or_default().to_owned();
            let target_method = req["method"].as_str().unwrap_or_default().to_owned();
            ctx.call_service(&target, &target_method, Payload::json(&req["payload"])?)
                .await
        })
    }
}

impl PluginInstance for TestUiShellPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.ui.shell".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE_UI_SHELL.to_owned(), SERVICE_UI_SHELL_PROXY.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE_UI_SHELL)?;
            let _ = ctx.provide_service(SERVICE_UI_SHELL_PROXY)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service == SERVICE_UI_SHELL {
                if method == "register_slot_provider" {
                    let req: Value = input.parse_json()?;
                    self.providers
                        .providers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(req);
                }
                if method == "ui_action" {
                    return Payload::json(&json!({ "ok": true }));
                }
                return Ok(Payload::empty());
            }
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "ui shell stub not mounted"))?;
            let req: Value = input.parse_json()?;
            let target = req["service"].as_str().unwrap_or_default().to_owned();
            let target_method = req["method"].as_str().unwrap_or_default().to_owned();
            ctx.call_service(&target, &target_method, Payload::json(&req["payload"])?)
                .await
        })
    }
}

async fn registry_call(
    kernel: &Kernel,
    service: &str,
    method: &str,
    payload: Value,
) -> Result<Value, KernelError> {
    let proxy = if method == "render_ui" {
        SERVICE_UI_SHELL_PROXY
    } else {
        SERVICE_UI_REGISTRY_PROXY
    };
    call_json(
        kernel,
        proxy,
        "call",
        json!({ "service": service, "method": method, "payload": payload }),
    )
    .await
}

fn render_slot(slot: &str) -> Value {
    json!({ "slot": slot })
}

fn ui_action_req(action_id: &str, payload: Value) -> Value {
    json!({
        "surface_id": "t", "plugin_id": "dyna.ui", "service": "service.dyna_ui",
        "action_id": action_id, "payload": payload
    })
}

async fn mount_ui_kernel() -> Result<(Kernel, Arc<TestUiRegistryPlugin>), KernelError> {
    let kernel = mount_base_kernel(
        Arc::new(MockLlmPlugin::default()),
        Arc::new(MockCodeModePlugin::default()),
    )
    .await?;
    let registry = Arc::new(TestUiRegistryPlugin::default());
    let _ = kernel
        .register_plugin(registry.clone() as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    let shell = Arc::new(TestUiShellPlugin {
        ctx: Mutex::new(None),
        providers: registry.clone(),
    });
    let _ = kernel
        .register_plugin(shell as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaUiNativePlugin::new()), Payload::empty())
        .await?;
    let cfg = Payload::json(&json!({ "model_config": mock_model_config() }))?;
    let _ = kernel
        .register_plugin(Arc::new(DynaRoomsNativePlugin::new()), cfg)
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaOpsNativePlugin::new()), Payload::empty())
        .await?;
    Ok((kernel, registry))
}

#[tokio::test]
async fn e2e_ui_slots_render_and_route_actions_through_dyna_ui() {
    let (kernel, registry) = mount_ui_kernel().await.unwrap();

    let provider_ids: Vec<String> = registry
        .providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|p| p["id"].as_str().map(str::to_owned))
        .collect();
    assert!(!provider_ids.iter().any(|id| id == "dyna.rooms.header-controls"));
    for expected in [
        "dyna.rooms.main-view",
        "dyna.rooms.sessions-panel",
        "dyna.ops.status-pill",
        "dyna.ops.composer-banner",
    ] {
        assert!(provider_ids.iter().any(|id| id == expected), "missing provider {expected}");
    }

    let (room_id, _root_id) = create_room_ids(&kernel).await.unwrap();
    let select = ui_action_req("ui.select_room", json!({ "room_id": &room_id }));
    let selected = registry_call(&kernel, "service.dyna_ui", "ui_action", select.clone())
        .await
        .unwrap();
    assert_eq!(selected["ok"], true);

    let sessions = registry_call(&kernel, "service.dyna_rooms", "render_ui", render_slot("dyna.sessions"))
        .await
        .unwrap();
    assert!(sessions.to_string().contains("ui.select_session"));

    let pause = ui_action_req("rooms.set_paused", json!({ "room_id": &room_id, "paused": true }));
    let paused = registry_call(&kernel, "service.dyna_rooms", "ui_action", pause)
        .await
        .unwrap();
    assert_eq!(paused["ok"], true, "{paused}");
    let header = registry_call(&kernel, "service.dyna_rooms", "render_ui", render_slot("dyna_rooms_main"))
        .await
        .unwrap();
    let header = header.to_string();
    assert!(!header.contains("Paused"), "{header}");

    let pill = registry_call(&kernel, "service.dyna_ops", "render_ui", render_slot("status_bar"))
        .await
        .unwrap();
    assert!(!pill.to_string().contains("pending"), "{pill}");
}
