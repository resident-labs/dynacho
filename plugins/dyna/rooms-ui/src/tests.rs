use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dyna_room::api::{PostRes, SessionRecord, StartSessionRes};
use dyna_room::types::{Principal, Surface};
use dyna_rooms::DynaRoomsNativePlugin;
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::tools::InvokeToolRes;
use nacho_host_local::SqliteStoragePlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::api::{self, CallMeta, UiState};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{CONTEXT_SERVICE, ID, PROFILES_SERVICE, ROOMS_SERVICE, SERVICE};
use crate::rooms;

mod attachments;
mod commands;
mod composer_suggest;
mod event_rows;
mod feed_event_runs;
mod feed_tail;
mod forward;
mod mentions;
mod panel_holds;
mod post_body;
mod room_composer;
mod room_feed;
mod session_activity;
mod session_chat;
mod session_handoff;
mod session_incoming_sender;
mod session_notices;
mod session_page;
mod session_panel;
mod session_post;
mod session_profile;
mod session_quiet_runs;
mod session_quota_wait;
mod session_stop;
mod session_subcalls;
mod tool_images;
mod sessions_sidebar;
mod ui;
mod ui_slots;
mod ui_view;

const ROOMS_SESS_NS: &str = "dyna_rooms_sess";
const ROOMS_INDEX_NS: &str = "dyna_rooms_index";

type Events = Arc<Mutex<Vec<(String, Value)>>>;
type ServiceFn = Box<dyn Fn(&str, &str, &Value) -> Option<Result<Value, HostError>> + Send + Sync>;

struct EventRecorder {
    events: Events,
}

impl PluginInstance for EventRecorder {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.events".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.subscribe(nacho_contracts::topics::UI_UPDATED)?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let data: Value = data.parse_json().unwrap_or(Value::Null);
            self.events.lock().unwrap().push((topic.to_owned(), data));
            Ok(())
        })
    }
}

struct ProfilesStub;

impl PluginInstance for ProfilesStub {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.profiles".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![PROFILES_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(PROFILES_SERVICE)?;
            let _ = ctx.intercept("dyna.profiles.lookup", 0)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != "dyna.profiles.lookup" {
                return Ok(InterceptOutcome::Pass(data));
            }
            let input: Value = data.parse_json()?;
            if input["method"].as_str() != Some("get") {
                return Err(KernelError::plugin(
                    "unknown_method",
                    input["method"].as_str().unwrap_or_default(),
                ));
            }
            Ok(InterceptOutcome::Halt(Payload::json(
                &json!({ "profile": { "name": input["name"] } }),
            )?))
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method != "get" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let input: Value = input.parse_json()?;
            Payload::json(&json!({ "profile": { "name": input["name"] } }))
        })
    }
}

struct RuntimesStub {
    default_id: Mutex<String>,
    threads: Mutex<BTreeMap<String, String>>,
    cf_enabled: Mutex<bool>,
}

impl Default for RuntimesStub {
    fn default() -> Self {
        Self {
            default_id: Mutex::new("local".to_owned()),
            threads: Mutex::new(BTreeMap::new()),
            cf_enabled: Mutex::new(true),
        }
    }
}

impl RuntimesStub {
    fn list_value(&self) -> Value {
        let default_id = self.default_id.lock().unwrap().clone();
        let mut runtimes = vec![json!({
            "id": "local",
            "plugin_id": "nacho.runtime.local",
            "service": "service.runtime.local",
            "label": "Local",
            "icon": "laptop",
            "description": "test",
            "readiness": "ready"
        })];
        if *self.cf_enabled.lock().unwrap() {
            runtimes.push(json!({
                "id": "cloudflare",
                "plugin_id": "nacho.runtime.cloudflare",
                "service": "service.runtime.cloudflare",
                "label": "Cloudflare",
                "icon": "cloud",
                "description": "test",
                "readiness": "ready"
            }));
        }
        json!({ "default_runtime_id": default_id, "runtimes": runtimes })
    }
}

impl PluginInstance for RuntimesStub {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.runtimes".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::RUNTIMES.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::RUNTIMES)?;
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
            let val: Value = if input.body.is_empty() {
                Value::Null
            } else {
                input.parse_json()?
            };
            match method {
                "list" => Payload::json(&self.list_value()),
                "set_cf_enabled" => {
                    if let Some(enabled) = val["enabled"].as_bool() {
                        *self.cf_enabled.lock().unwrap() = enabled;
                    }
                    Payload::json(&Value::Null)
                }
                "set_default" => {
                    if let Some(id) = val["runtime_id"].as_str() {
                        *self.default_id.lock().unwrap() = id.to_owned();
                    }
                    Payload::json(&Value::Null)
                }
                "get_thread_runtime" => {
                    let sid = val["session_id"].as_str().unwrap_or_default().to_owned();
                    let assigned = self.threads.lock().unwrap().get(&sid).cloned();
                    let cf_enabled = *self.cf_enabled.lock().unwrap();
                    let effective = match assigned.as_deref() {
                        Some("cloudflare") if cf_enabled => "cloudflare".to_owned(),
                        Some("local") => "local".to_owned(),
                        _ => self.default_id.lock().unwrap().clone(),
                    };
                    Payload::json(&json!({
                        "session_id": sid,
                        "runtime_id": effective,
                        "assigned_runtime_id": assigned
                    }))
                }
                "set_thread_runtime" => {
                    let sid = val["session_id"].as_str().unwrap_or_default().to_owned();
                    let rt = val["runtime_id"].as_str().unwrap_or("local").to_owned();
                    self.threads.lock().unwrap().insert(sid, rt);
                    Payload::json(&Value::Null)
                }
                "unpin_compute" => Payload::json(&Value::Null),
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

#[derive(Default)]
struct FakeHost {
    ui_state: UiState,
    services: Option<ServiceFn>,
    rooms_kernel: OnceCell<Kernel>,
    feed_reads: Option<Arc<Mutex<Vec<u64>>>>,
    kv: Mutex<BTreeMap<(String, String), Value>>,
    events: Events,
    shell_calls: Mutex<Vec<(String, Value)>>,
    session_events: Mutex<Vec<Value>>,
    loop_running: Mutex<bool>,
    runtimes_cancel: Mutex<bool>,
    cancels: Mutex<Vec<(String, Value)>>,
    owner_offset: Mutex<i32>,
}

impl FakeHost {
    async fn kernel(&self) -> &Kernel {
        self.rooms_kernel
            .get_or_init(|| async {
                let kernel = Kernel::new();
                let storage = feed_tail::RecordingStorage {
                    inner: SqliteStoragePlugin::in_memory().unwrap(),
                    reads: self.feed_reads.clone(),
                };
                kernel
                    .register_plugin(Arc::new(storage), Payload::empty())
                    .await
                    .unwrap();
                kernel
                    .register_plugin(
                        Arc::new(session_log::SessionLogNativePlugin::new()),
                        Payload::empty(),
                    )
                    .await
                    .unwrap();
                let recorder = EventRecorder {
                    events: Arc::clone(&self.events),
                };
                kernel
                    .register_plugin(Arc::new(recorder), Payload::empty())
                    .await
                    .unwrap();
                kernel
                    .register_plugin(Arc::new(ProfilesStub), Payload::empty())
                    .await
                    .unwrap();
                kernel
                    .register_plugin(Arc::new(RuntimesStub::default()), Payload::empty())
                    .await
                    .unwrap();
                let rooms = Arc::new(DynaRoomsNativePlugin::new());
                kernel
                    .register_plugin(rooms, Payload::empty())
                    .await
                    .unwrap();
                kernel
            })
            .await
    }

    async fn kernel_call(
        &self,
        service: &str,
        method: &str,
        input: Value,
    ) -> Result<Value, HostError> {
        let payload = Payload::json(&input).map_err(host_error)?;
        let out = self
            .kernel()
            .await
            .call_service(service, method, payload)
            .await
            .map_err(host_error)?;
        if out.body.is_empty() {
            return Ok(Value::Null);
        }
        out.parse_json().map_err(host_error)
    }

    async fn rooms_kv_get(&self, namespace: &str, key: &str) -> Option<Value> {
        let req = KvGetReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        };
        let res = self
            .kernel_call(services::STORAGE, "kv_get", encode(&req).unwrap())
            .await;
        decode::<KvGetRes>(res.unwrap()).unwrap().value
    }

    async fn rooms_kv_put(&self, namespace: &str, key: &str, value: Value) {
        let req = KvPutReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value,
        };
        self.kernel_call(services::STORAGE, "kv_put", encode(&req).unwrap())
            .await
            .unwrap();
    }

    fn set_selection(&self, room_id: Option<&str>, session_id: Option<&str>) {
        self.kv.lock().unwrap().insert(
            ("dyna_ui_state".to_owned(), "selection".to_owned()),
            json!({ "active_room_id": room_id, "active_session_id": session_id }),
        );
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            ("service.ui.shell" | services::UI, _) => {
                self.shell_calls
                    .lock()
                    .unwrap()
                    .push((method.to_owned(), input));
                Ok(Value::Null)
            }
            (services::STORAGE, _) => self.storage(method, input),
            (CONTEXT_SERVICE, "owner_clock") => {
                Ok(json!({ "owner_utc_offset_minutes": *self.owner_offset.lock().unwrap() }))
            }
            (services::SESSION, "get_events") => Ok(self.get_events(&input)),
            (services::LOOP, "turn_status") => Ok(json!({
                "session_id": input["session_id"],
                "running": *self.loop_running.lock().unwrap(),
                "step": 0
            })),
            (svc @ (services::RUNTIMES | services::LOOP), "cancel_turn")
                if svc == services::LOOP || *self.runtimes_cancel.lock().unwrap() =>
            {
                self.cancels.lock().unwrap().push((svc.to_owned(), input));
                Ok(Value::Null)
            }
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }

    fn storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut kv = self.kv.lock().unwrap();
        match method {
            "kv_get" => {
                let req: KvGetReq = decode(input)?;
                let value = kv.get(&(req.namespace, req.key)).cloned();
                encode(&KvGetRes { value })
            }
            "kv_put" => {
                let req: KvPutReq = decode(input)?;
                kv.insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            "kv_delete" => {
                let req: KvDeleteReq = decode(input)?;
                kv.remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            "kv_list" => {
                let req: KvListReq = decode(input)?;
                let entries = kv
                    .iter()
                    .filter(|((ns, key), _)| ns == &req.namespace && key.starts_with(&req.prefix))
                    .map(|((_, key), value)| KvEntry {
                        key: key.clone(),
                        value: value.clone(),
                    })
                    .collect();
                encode(&KvListRes { entries })
            }
            _ => Err(HostError::new(
                "service_not_found",
                format!("storage.{method}"),
            )),
        }
    }

    fn get_events(&self, input: &Value) -> Value {
        let session_id = input["session_id"].as_str();
        let after = input["after_seq"].as_u64().unwrap_or(0);
        let limit = input["limit"].as_u64().map_or(1000, |n| n as usize);
        let events: Vec<Value> = self
            .session_events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                session_id.is_none_or(|sid| e["session_id"].as_str() == Some(sid))
                    && e["seq"].as_u64().unwrap_or(0) > after
            })
            .take(limit)
            .cloned()
            .collect();
        json!({ "events": events })
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if let Some(res) = self
            .services
            .as_ref()
            .and_then(|hook| hook(service, method, &input))
        {
            return Box::pin(async move { res });
        }
        if service == ROOMS_SERVICE
            || (service == services::RUNTIMES
                && matches!(
                    method,
                    "list"
                        | "set_default"
                        | "set_cf_enabled"
                        | "get_thread_runtime"
                        | "set_thread_runtime"
                        | "list_thread_runtimes"
                ))
        {
            return Box::pin(self.kernel_call(service, method, input));
        }
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.events.lock().unwrap().push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
    }

    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }
}

fn host_error(error: KernelError) -> HostError {
    match error {
        KernelError::ServiceNotFound(svc) => HostError::new("service_not_found", svc),
        KernelError::Plugin { code, message } => HostError::new(code, message),
        other => HostError::new("kernel", other.to_string()),
    }
}

#[derive(Deserialize)]
struct RoomRef {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct CreateRoomRes {
    room: RoomRef,
    root_session: SessionRecord,
}

async fn owner_call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    if matches!(method, "render_ui" | "ui_action") {
        let meta = CallMeta {
            service: SERVICE,
            method,
        };
        return api::dispatch(&host.ui_state, host, meta, input).await;
    }
    host.kernel_call(ROOMS_SERVICE, method, input).await
}

async fn link_call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    host.kernel_call(ROOMS_SERVICE, method, input).await
}

async fn tool_call(
    host: &FakeHost,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let input = json!({
        "session_id": session_id,
        "tool_name": tool_name,
        "arguments": arguments
    });
    decode(
        host.kernel_call(ROOMS_SERVICE, "invoke_tool", input)
            .await
            .unwrap(),
    )
    .unwrap()
}

async fn hold_wakes(host: &FakeHost, room_id: &str, session_id: &str) {
    let input = json!({"room_id": room_id, "session_id": session_id, "paused": true});
    host.kernel_call(ROOMS_SERVICE, "set_session_paused", input)
        .await
        .unwrap();
}

async fn setup_room(host: &FakeHost) -> CreateRoomRes {
    let created: CreateRoomRes = decode(
        owner_call(
            host,
            "create_room",
            json!({"name": "dyna", "root_profile": "test"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    hold_wakes(host, &created.room.id, &created.root_session.id).await;
    created
}

async fn start_child(host: &FakeHost, room_id: &str, name: &str, parent: &str) -> StartSessionRes {
    let input = json!({"room_id": room_id, "name": name, "parent": parent, "profile": "test"});
    let started: StartSessionRes = decode(
        owner_call(host, "owner_start_session", input)
            .await
            .unwrap(),
    )
    .unwrap();
    hold_wakes(host, room_id, &started.session.id).await;
    started
}

async fn set_active_turn(host: &FakeHost, session_id: &str, turn_id: &str) {
    let key = format!("sess:{session_id}");
    let mut runtime = host
        .rooms_kv_get(ROOMS_SESS_NS, &key)
        .await
        .unwrap_or_else(|| json!({}));
    runtime["active_turn"] = json!({ "turn_id": turn_id, "started_at_ms": 100 });
    host.rooms_kv_put(ROOMS_SESS_NS, &key, runtime).await;
}

async fn drop_feed_head(host: &FakeHost, room_id: &str) {
    let req = KvDeleteReq {
        namespace: ROOMS_INDEX_NS.to_owned(),
        key: format!("feed_head:{room_id}"),
    };
    host.kernel_call(services::STORAGE, "kv_delete", encode(&req).unwrap())
        .await
        .unwrap();
}
