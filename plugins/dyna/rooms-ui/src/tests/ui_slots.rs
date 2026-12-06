use dyna_ui::DynaUiNativePlugin;
use nacho_contracts::ui::UiActionRes;

use super::*;
use crate::manifest::UI_SHELL;
use crate::native::DynaRoomsUiNativePlugin;

#[derive(Default)]
struct ShellStub {
    calls: Mutex<Vec<(String, Value)>>,
}

impl PluginInstance for ShellStub {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.ui.shell".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![
                UI_SHELL.to_owned(),
                services::UI.to_owned(),
                services::RUNTIMES.to_owned(),
            ],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(UI_SHELL)?;
            let _ = ctx.provide_service(services::UI)?;
            let _ = ctx.provide_service(services::RUNTIMES)?;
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
            let req: Value = input.parse_json().unwrap_or(Value::Null);
            self.calls.lock().unwrap().push((method.to_owned(), req.clone()));
            if service == services::RUNTIMES {
                return match method {
                    "list" => Payload::json(&json!({
                        "default_runtime_id": "local",
                        "runtimes": [{
                            "id": "local",
                            "plugin_id": "nacho.runtime.local",
                            "service": "service.runtime.local",
                            "label": "Local",
                            "icon": "laptop",
                            "description": "test",
                            "readiness": "ready"
                        }]
                    })),
                    "get_thread_runtime" => Payload::json(&json!({
                        "session_id": req["session_id"].as_str().unwrap_or_default(),
                        "runtime_id": "local",
                        "assigned_runtime_id": "local"
                    })),
                    _ => Payload::json(&Value::Null),
                };
            }
            if method == "ui_action" {
                return Payload::json(&json!({ "ok": true, "message": null, "data": null }));
            }
            Ok(Payload::empty())
        })
    }
}

async fn call(kernel: &Kernel, service: &str, method: &str, input: Value) -> Value {
    let out = kernel
        .call_service(service, method, Payload::json(&input).unwrap())
        .await
        .unwrap();
    out.parse_json().unwrap()
}

fn action(service: &str, action_id: &str, payload: Value) -> Value {
    json!({
        "surface_id": "t",
        "plugin_id": "test",
        "service": service,
        "action_id": action_id,
        "payload": payload,
    })
}

async fn mounted() -> (Kernel, Arc<ShellStub>) {
    let kernel = Kernel::new();
    let shell = Arc::new(ShellStub::default());
    let plugins: [Arc<dyn PluginInstance>; 7] = [
        Arc::new(SqliteStoragePlugin::in_memory().unwrap()),
        Arc::new(session_log::SessionLogNativePlugin::new()),
        shell.clone(),
        Arc::new(ProfilesStub),
        Arc::new(DynaUiNativePlugin::new()),
        Arc::new(DynaRoomsNativePlugin::new()),
        Arc::new(DynaRoomsUiNativePlugin::new()),
    ];
    for plugin in plugins {
        kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    (kernel, shell)
}

#[tokio::test]
async fn the_screens_register_their_view_and_slots_at_mount() {
    let (_kernel, shell) = mounted().await;
    let calls = shell.calls.lock().unwrap().clone();
    for (slot, id, priority) in [
        ("dyna_rooms_main", "dyna.rooms.main-view", 10),
        ("dyna.sessions", "dyna.rooms.sessions-panel", 10),
        ("dyna_rooms_session", "dyna.rooms.session-view", 10),
    ] {
        let provider = calls
            .iter()
            .find(|(method, req)| method == "register_slot_provider" && req["id"] == id)
            .map(|(_, req)| req)
            .unwrap_or_else(|| panic!("missing provider {id}"));
        assert_eq!(provider["slot"], slot);
        assert_eq!(provider["plugin_id"], ID);
        assert_eq!(provider["service"], SERVICE);
        assert_eq!(provider["priority"], priority);
    }
    assert!(
        !calls
            .iter()
            .any(|(method, req)| method == "register_slot_provider" && req["slot"] == "home_cards")
    );
    assert!(calls.iter().any(|(method, req)| method == "register_view"
        && req["id"] == "dyna.room"
        && req["plugin_id"] == ID));
}

#[tokio::test]
async fn the_screens_follow_the_selection_dyna_ui_keeps_and_route_a_pause_to_rooms() {
    let (kernel, _shell) = mounted().await;
    let created: CreateRoomRes = decode(
        call(
            &kernel,
            ROOMS_SERVICE,
            "create_room",
            json!({"name": "dyna", "root_profile": "test"}),
        )
        .await,
    )
    .unwrap();
    let room_id = created.room.id;
    let select = action(
        "service.dyna_ui",
        "ui.select_room",
        json!({ "room_id": &room_id }),
    );
    let selected: UiActionRes =
        decode(call(&kernel, "service.dyna_ui", "ui_action", select).await).unwrap();
    assert!(selected.ok, "{:?}", selected.message);

    let sessions = call(
        &kernel,
        SERVICE,
        "render_ui",
        json!({ "slot": "dyna.sessions" }),
    )
    .await;
    assert!(sessions.to_string().contains("ui.select_session"));

    let pause = action(
        SERVICE,
        "rooms.set_paused",
        json!({ "room_id": &room_id, "paused": true }),
    );
    let paused: UiActionRes = decode(call(&kernel, SERVICE, "ui_action", pause).await).unwrap();
    assert!(paused.ok, "{:?}", paused.message);
    let listed = call(&kernel, ROOMS_SERVICE, "list_rooms", json!({})).await;
    assert_eq!(listed["rooms"][0]["paused"], json!(true));
}
