#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dyna_rooms::DynaRoomsNativePlugin;
use nacho_compute_registry::ComputeRegistryNativePlugin;
use nacho_contracts::services;
use nacho_durable_loop::DurableLoopNativePlugin;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use nacho_runtime_registry::RuntimeRegistryNativePlugin;
use serde_json::{Value, json};
use session_log::SessionLogNativePlugin;

use super::support::{
    MemoryStoragePlugin, MockCodeModePlugin, MockLlmPlugin, MockProfilesPlugin, SERVICE_ROOMS,
    TestOwnerPlugin, call_json,
};

struct TestKernelControl {
    cf_active: Arc<AtomicBool>,
    ctx: Mutex<Option<Context>>,
    status_calls: AtomicUsize,
    switch_on_call: Mutex<Option<(usize, String, String)>>,
    switch_done: Arc<AtomicBool>,
}

impl TestKernelControl {
    fn new(cf_active: Arc<AtomicBool>) -> Self {
        Self {
            cf_active,
            ctx: Mutex::new(None),
            status_calls: AtomicUsize::new(0),
            switch_on_call: Mutex::new(None),
            switch_done: Arc::new(AtomicBool::new(false)),
        }
    }

    fn arm_switch_on_status(&self, call_num: usize, room_id: String, session_id: String) {
        self.status_calls.store(0, Ordering::SeqCst);
        self.switch_done.store(false, Ordering::SeqCst);
        *self.switch_on_call.lock().unwrap() = Some((call_num, room_id, session_id));
    }
}

impl PluginInstance for TestKernelControl {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.kernel.control".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::KERNEL_CONTROL.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::KERNEL_CONTROL)?;
            *self.ctx.lock().unwrap() = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method != "status" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let n = self.status_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let pending = {
                let mut guard = self.switch_on_call.lock().unwrap();
                if guard.as_ref().is_some_and(|(target, _, _)| *target == n) {
                    guard.take()
                } else {
                    None
                }
            };
            if let Some((_, room_id, session_id)) = pending {
                let ctx = self.ctx.lock().unwrap().clone().unwrap();
                let payload = Payload::json(&json!({
                    "room_id": room_id,
                    "session_id": session_id,
                    "runtime": "cloudflare"
                }))?;
                let _ = ctx
                    .call_service("service.test_owner", "owner_set_session_runtime", payload)
                    .await?;
                self.switch_done.store(true, Ordering::SeqCst);
            }
            let mut plugins = vec![json!({ "id": "nacho.runtime.local", "state": "Active" })];
            if self.cf_active.load(Ordering::SeqCst) {
                plugins.push(json!({ "id": "nacho.runtime.cloudflare", "state": "Active" }));
            }
            Payload::json(&json!({ "plugins": plugins }))
        })
    }
}

#[derive(Default)]
struct RecordingComputeProvider {
    ensures: AtomicUsize,
    clears: AtomicUsize,
}

impl PluginInstance for RecordingComputeProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.compute.provider".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.compute.mock".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.compute.mock")?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let val: Value = input.parse_json().unwrap_or(Value::Null);
            let sid = val["session_id"].as_str().unwrap_or_default().to_owned();
            match method {
                "ensure" => {
                    self.ensures.fetch_add(1, Ordering::SeqCst);
                    Payload::json(&json!({
                        "session_id": sid,
                        "provider_id": "mock-box",
                        "service": "service.compute.mock",
                        "tier": "container",
                        "capabilities": [],
                        "generation": "gen-1"
                    }))
                }
                "clear" => {
                    self.clears.fetch_add(1, Ordering::SeqCst);
                    Payload::json(&Value::Null)
                }
                "status" => Payload::json(&json!({
                    "session_id": sid,
                    "runtime_id": "mock-box",
                    "state": "awake"
                })),
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

struct RealRegistryHarness {
    kernel: Kernel,
    cf_active: Arc<AtomicBool>,
    control: Arc<TestKernelControl>,
    compute: Arc<RecordingComputeProvider>,
}

async fn mount_real_registry_harness() -> RealRegistryHarness {
    let kernel = Kernel::new();
    let cf_active = Arc::new(AtomicBool::new(true));
    let control = Arc::new(TestKernelControl::new(Arc::clone(&cf_active)));
    let compute = Arc::new(RecordingComputeProvider::default());
    let plugins: Vec<Arc<dyn PluginInstance>> = vec![
        Arc::new(MemoryStoragePlugin::default()),
        Arc::new(SessionLogNativePlugin::new()),
        Arc::new(MockLlmPlugin::default()),
        Arc::new(MockCodeModePlugin::default()),
        Arc::clone(&control) as Arc<dyn PluginInstance>,
        Arc::clone(&compute) as Arc<dyn PluginInstance>,
        Arc::new(ComputeRegistryNativePlugin::new()),
        Arc::new(RuntimeRegistryNativePlugin::new()),
        Arc::new(DurableLoopNativePlugin::new()),
        Arc::new(TestOwnerPlugin::default()),
        Arc::new(MockProfilesPlugin),
        Arc::new(DynaRoomsNativePlugin::new()),
    ];
    for plugin in plugins {
        let _ = kernel.register_plugin(plugin, Payload::empty()).await.unwrap();
    }
    register_registries(&kernel).await;
    RealRegistryHarness {
        kernel,
        cf_active,
        control,
        compute,
    }
}

async fn register_registries(kernel: &Kernel) {
    let local = json!({
        "target": {
            "id": "local",
            "plugin_id": "nacho.runtime.local",
            "service": services::LOOP,
            "label": "Local",
            "icon": "laptop",
            "description": "local",
            "readiness": "ready"
        }
    });
    let cf = json!({
        "target": {
            "id": "cloudflare",
            "plugin_id": "nacho.runtime.cloudflare",
            "service": "service.runtime.cloudflare",
            "label": "Cloudflare",
            "icon": "cloud",
            "description": "cf",
            "readiness": "ready"
        }
    });
    let _: Value = call_json(kernel, services::RUNTIMES, "register", local).await.unwrap();
    let _: Value = call_json(kernel, services::RUNTIMES, "register", cf).await.unwrap();
    let provider = json!({
        "provider": {
            "id": "mock-box",
            "plugin_id": "test.compute.provider",
            "service": "service.compute.mock",
            "label": "Mock Box",
            "description": "mock",
            "tier": "container",
            "capabilities": [],
            "readiness": "ready"
        }
    });
    let _: Value = call_json(kernel, services::COMPUTE, "register", provider).await.unwrap();
}

#[tokio::test]
async fn disabled_cloudflare_binding_fails_closed_on_wake_and_close_with_real_registries() {
    let harness = mount_real_registry_harness().await;
    let created: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "create_room",
        json!({ "name": "cf-real", "root_profile": "mock", "runtime": "cloudflare" }),
    )
    .await
    .unwrap();
    let room_id = created["room"]["id"].as_str().unwrap().to_owned();
    let root_id = created["root_session"]["id"].as_str().unwrap().to_owned();
    let child: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "owner_start_session",
        json!({ "room_id": room_id, "name": "worker", "parent": root_id, "profile": "mock" }),
    )
    .await
    .unwrap();
    let child_id = child["session"]["id"].as_str().unwrap().to_owned();

    harness.cf_active.store(false, Ordering::SeqCst);

    let _: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({ "room_id": room_id, "text": "wake disabled cf" }),
    )
    .await
    .unwrap();
    let _ = super::wait_for_feed_text(&harness.kernel, &room_id, "no active assigned loop runtime")
        .await
        .unwrap();
    assert_eq!(harness.compute.ensures.load(Ordering::SeqCst), 0);
    let pin: Value = call_json(
        &harness.kernel,
        services::COMPUTE,
        "get_session_compute",
        json!({ "session_id": root_id }),
    )
    .await
    .unwrap();
    assert!(pin["provider_id"].is_null());

    let _: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": child_id }),
    )
    .await
    .unwrap();
    let _ = super::wait_for_feed_text(&harness.kernel, &room_id, "could not release their sandboxes")
        .await
        .unwrap();
    assert_eq!(harness.compute.clears.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn interleaved_runtime_switch_during_workspace_admission_prevents_wrong_side_pin() {
    let harness = mount_real_registry_harness().await;
    let created: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "create_room",
        json!({ "name": "race-real", "root_profile": "mock", "runtime": "local" }),
    )
    .await
    .unwrap();
    let room_id = created["room"]["id"].as_str().unwrap().to_owned();
    let root_id = created["root_session"]["id"].as_str().unwrap().to_owned();

    harness
        .control
        .arm_switch_on_status(3, room_id.clone(), root_id.clone());

    let _: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({ "room_id": room_id, "text": "race wake" }),
    )
    .await
    .unwrap();
    let _ = super::wait_for_feed_text(
        &harness.kernel,
        &room_id,
        "session loop runtime changed from 'local' to 'cloudflare' during workspace admission",
    )
    .await
    .unwrap();
    assert!(harness.control.switch_done.load(Ordering::SeqCst));
    assert_eq!(harness.compute.ensures.load(Ordering::SeqCst), 0);
    let pin: Value = call_json(
        &harness.kernel,
        services::COMPUTE,
        "get_session_compute",
        json!({ "session_id": root_id }),
    )
    .await
    .unwrap();
    assert!(pin["provider_id"].is_null());
}
