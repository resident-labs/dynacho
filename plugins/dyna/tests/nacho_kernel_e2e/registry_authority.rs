#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use dyna_rooms::DynaRoomsNativePlugin;
use nacho_compute_registry::ComputeRegistryNativePlugin;
use nacho_contracts::compute::{ComputeEnsureReq, ComputeSessionReq, SessionComputeRes};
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
            let mut plugins = vec![
                json!({ "id": "nacho.runtime.local", "state": "Active" }),
                json!({ "id": "test.compute.provider", "state": "Active" }),
            ];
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
                "capacity" => Payload::json(&json!({
                    "admission": "open",
                    "available_slots": 4,
                    "active_sessions": 0
                })),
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
    llm: Arc<MockLlmPlugin>,
    cf_active: Arc<AtomicBool>,
    compute: Arc<RecordingComputeProvider>,
}

async fn mount_real_registry_harness() -> RealRegistryHarness {
    let kernel = Kernel::new();
    let llm = Arc::new(MockLlmPlugin::default());
    let cf_active = Arc::new(AtomicBool::new(true));
    let compute = Arc::new(RecordingComputeProvider::default());
    let plugins: Vec<Arc<dyn PluginInstance>> = vec![
        Arc::new(MemoryStoragePlugin::default()),
        Arc::new(SessionLogNativePlugin::new()),
        Arc::clone(&llm) as Arc<dyn PluginInstance>,
        Arc::new(MockCodeModePlugin::default()),
        Arc::new(TestKernelControl {
            cf_active: Arc::clone(&cf_active),
        }),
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
        llm,
        cf_active,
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
            "admission": "open"
        }
    });
    let _: Value = call_json(kernel, services::COMPUTE, "register", provider).await.unwrap();
}

async fn session_pin(kernel: &Kernel, session_id: &str) -> SessionComputeRes {
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    call_json(
        kernel,
        services::COMPUTE,
        "get_session_compute",
        serde_json::to_value(req).unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn real_registries_allocate_only_on_explicit_compute_never_on_rooms_wake() {
    let harness = mount_real_registry_harness().await;
    let created: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "create_room",
        json!({ "name": "lazy-local", "root_profile": "mock", "runtime": "local" }),
    )
    .await
    .unwrap();
    let room_id = created["room"]["id"].as_str().unwrap().to_owned();
    let root_id = created["root_session"]["id"].as_str().unwrap().to_owned();

    harness.llm.push("hello without compute", Vec::new());
    let _: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({ "room_id": room_id, "text": "hi local" }),
    )
    .await
    .unwrap();
    let _ = super::wait_for_feed_text(&harness.kernel, &room_id, "hello without compute")
        .await
        .unwrap();
    assert_eq!(harness.compute.ensures.load(Ordering::SeqCst), 0);
    assert!(session_pin(&harness.kernel, &root_id).await.pin.is_none());

    let ensure_req = ComputeEnsureReq {
        session_id: root_id.clone(),
        min_tier: None,
        required_capabilities: Vec::new(),
    };
    let _: Value = call_json(
        &harness.kernel,
        services::COMPUTE,
        "ensure",
        serde_json::to_value(ensure_req).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(harness.compute.ensures.load(Ordering::SeqCst), 1);
    let pinned = session_pin(&harness.kernel, &root_id).await;
    assert_eq!(
        pinned.pin.as_ref().map(|p| p.provider_id.as_str()),
        Some("mock-box")
    );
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
    let _ = super::wait_for_feed_text(
        &harness.kernel,
        &room_id,
        "assigned loop runtime 'cloudflare' is unavailable",
    )
    .await
    .unwrap();
    assert_eq!(harness.compute.ensures.load(Ordering::SeqCst), 0);
    assert!(session_pin(&harness.kernel, &root_id).await.pin.is_none());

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
async fn unbound_session_fails_closed_on_wake_without_dispatch_or_persisting_assignment() {
    let harness = mount_real_registry_harness().await;
    let created: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "create_room",
        json!({ "name": "unbound-real", "root_profile": "mock", "runtime": "local" }),
    )
    .await
    .unwrap();
    let room_id = created["room"]["id"].as_str().unwrap().to_owned();
    let root_id = created["root_session"]["id"].as_str().unwrap().to_owned();

    let _: Value = call_json(
        &harness.kernel,
        services::STORAGE,
        "kv_delete",
        json!({ "namespace": "runtime_threads", "key": root_id }),
    )
    .await
    .unwrap();
    harness.llm.push("should never run", Vec::new());

    let _: Value = call_json(
        &harness.kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({ "room_id": room_id, "text": "wake unbound" }),
    )
    .await
    .unwrap();
    let _ = super::wait_for_feed_text(&harness.kernel, &room_id, "no active assigned loop runtime")
        .await
        .unwrap();
    assert!(harness.llm.recorded().is_empty());
    assert_eq!(harness.compute.ensures.load(Ordering::SeqCst), 0);
    assert!(session_pin(&harness.kernel, &root_id).await.pin.is_none());
    let listed: Value = call_json(
        &harness.kernel,
        services::RUNTIMES,
        "list_thread_runtimes",
        Value::Null,
    )
    .await
    .unwrap();
    assert!(listed["assignments"].get(&root_id).is_none());
}
