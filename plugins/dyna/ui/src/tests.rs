#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{ID, ROOMS_SERVICE, SERVICE};
use crate::models::UiSelection;
use crate::store;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    owner_calls: Mutex<Vec<(String, Value)>>,
    shell_calls: Mutex<Vec<(String, Value)>>,
    sessions_slot: Mutex<Option<Vec<Value>>>,
    settings_slot: Mutex<Option<Vec<Value>>>,
    settings_sections: Mutex<Vec<Value>>,
    studio: Mutex<Value>,
    events: Mutex<Vec<(String, Value)>>,
    rooms: Mutex<Option<Value>>,
    repos: Mutex<Vec<Value>>,
    profiles: Mutex<Option<Value>>,
    runtimes: Mutex<Option<Value>>,
    kernel_status: Mutex<Option<Value>>,
    marketplace: Mutex<Option<Value>>,
    marketplace_calls: Mutex<usize>,
    machines: Mutex<Option<Value>>,
    machine_eligibility: Mutex<BTreeMap<String, Vec<String>>>,
    failing: Mutex<BTreeMap<String, String>>,
}

impl FakeHost {
    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        if let Some(message) = self
            .failing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("kv_get")
            .cloned()
        {
            return Err(HostError::new("storage_error", message));
        }
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        if let Some(message) = self
            .failing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("kv_put")
            .cloned()
        {
            return Err(HostError::new("storage_error", message));
        }
        let req: KvPutReq = decode(input)?;
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((req.namespace, req.key), req.value);
        Ok(json!({ "ok": true }))
    }

    fn room_list(&self) -> Value {
        let rooms = self.rooms.lock().unwrap_or_else(|e| e.into_inner());
        rooms.clone().unwrap_or_else(|| {
            json!([
                { "id": "r1", "name": "dyna", "paused": false },
                { "id": "r2", "name": "work", "paused": false },
            ])
        })
    }

    fn room(&self, room_id: &Value) -> Result<Value, HostError> {
        let rooms = self.room_list();
        for room in rooms.as_array().into_iter().flatten() {
            if &room["id"] == room_id {
                return Ok(room.clone());
            }
        }
        Err(HostError::new("not_found", "room not found"))
    }

    fn shell(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "render_slot" => {
                let nodes = if input["slot"] == crate::shell::SLOT_SESSIONS {
                    self.sessions_slot.lock().unwrap_or_else(|e| e.into_inner())
                } else {
                    self.settings_slot.lock().unwrap_or_else(|e| e.into_inner())
                };
                nodes
                    .as_ref()
                    .map(|nodes| json!({ "nodes": nodes }))
                    .ok_or_else(|| HostError::new("render_failed", "no providers"))
            }
            "list_extensions" => {
                let sections = self.settings_sections.lock().unwrap_or_else(|e| e.into_inner());
                Ok(json!({ "settings_sections": *sections }))
            }
            "get_state" => {
                let studio = self.studio.lock().unwrap_or_else(|e| e.into_inner());
                Ok(if studio.is_null() {
                    json!({})
                } else {
                    studio.clone()
                })
            }
            "ui_action" => {
                self.shell_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(("ui_action".to_owned(), input.clone()));
                Ok(json!({ "ok": true }))
            }
            m => {
                self.shell_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((m.to_owned(), input));
                Ok(Value::Null)
            }
        }
    }

    fn record(&self, service: &str, method: &str, input: Value) -> Result<(), HostError> {
        self.owner_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((format!("{service}.{method}"), input));
        let failing = self.failing.lock().unwrap_or_else(|e| e.into_inner());
        match failing.get(method) {
            Some(message) => Err(HostError::new("failed", message.clone())),
            None => Ok(()),
        }
    }

    fn profile_list(&self) -> Result<Value, HostError> {
        if let Some(message) = self
            .failing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("list_profiles")
            .cloned()
        {
            return Err(HostError::new("failed", message));
        }
        let profiles = self.profiles.lock().unwrap_or_else(|e| e.into_inner());
        Ok(profiles.clone().unwrap_or_else(|| {
            json!([
                { "name": "opus", "model": "claude-opus" },
                { "name": "sonnet", "model": "claude-sonnet" },
            ])
        }))
    }

    fn repo_list(&self, input: Value) -> Result<Value, HostError> {
        if let Some(message) = self
            .failing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("list_repos")
            .cloned()
        {
            return Err(HostError::new("failed", message));
        }
        let room_id = input["room_id"].as_str().unwrap_or_default();
        let repos = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        let filtered: Vec<Value> = repos
            .iter()
            .filter(|r| room_id.is_empty() || r["room_id"] == room_id)
            .cloned()
            .collect();
        Ok(json!({ "repos": filtered }))
    }

    fn repo_register(&self, input: Value) -> Result<Value, HostError> {
        self.record(ROOMS_SERVICE, "register_repo", input.clone())?;
        let mut repos = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        let req_repo = input["repo"].as_str().unwrap_or_default();
        let req_room = input["room_id"].as_str().unwrap_or_default();
        if let Some(existing) = repos.iter_mut().find(|r| {
            r["room_id"] == req_room
                && r["repo"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(req_repo))
        }) {
            if let Some(pr_events) = input["pr_events"].as_bool() {
                existing["pr_events"] = json!(pr_events);
            }
        } else {
            repos.push(json!({
                "repo": req_repo,
                "room_id": req_room,
                "pr_events": input["pr_events"].as_bool().unwrap_or(false),
            }));
        }
        Ok(json!({ "ok": true }))
    }

    fn repo_set_pr_events(&self, input: Value) -> Result<Value, HostError> {
        self.record(ROOMS_SERVICE, "set_repo_pr_events", input.clone())?;
        let mut repos = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        let req_repo = input["repo"].as_str().unwrap_or_default();
        let req_room = input["room_id"].as_str().unwrap_or_default();
        let Some(existing) = repos.iter_mut().find(|r| {
            r["room_id"] == req_room
                && r["repo"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(req_repo))
        }) else {
            return Err(HostError::new("not_found", "repository is not registered"));
        };
        existing["pr_events"] = json!(input["pr_events"].as_bool().unwrap_or(false));
        Ok(json!({ "ok": true }))
    }

    fn repo_unregister(&self, input: Value) -> Result<Value, HostError> {
        self.record(ROOMS_SERVICE, "unregister_repo", input.clone())?;
        let mut repos = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        let req_repo = input["repo"].as_str().unwrap_or_default();
        let req_room = input["room_id"].as_str().unwrap_or_default();
        repos.retain(|r| {
            let same_repo = r["repo"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(req_repo));
            let same_room = req_room.is_empty() || r["room_id"] == req_room;
            !(same_repo && same_room)
        });
        Ok(json!({ "ok": true }))
    }

    fn kernel_status_call(&self) -> Result<Value, HostError> {
        if let Some(message) = self
            .failing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("kernel_status")
            .cloned()
        {
            return Err(HostError::new("failed", message));
        }
        let status = self.kernel_status.lock().unwrap_or_else(|e| e.into_inner());
        Ok(status.clone().unwrap_or_else(|| json!({ "plugins": [] })))
    }

    fn marketplace_refresh_call(&self, input: &Value) -> Result<Value, HostError> {
        let valid_input = input.is_null()
            || input
                .as_object()
                .is_some_and(serde_json::Map::is_empty);
        if !valid_input {
            return Err(HostError::new("invalid_input", "refresh takes no fields"));
        }
        *self
            .marketplace_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner()) += 1;
        if let Some(message) = self
            .failing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("marketplace_refresh")
            .cloned()
        {
            return Err(HostError::new("failed", message));
        }
        let catalog = self.marketplace.lock().unwrap_or_else(|e| e.into_inner());
        Ok(catalog
            .clone()
            .unwrap_or_else(|| json!({ "plugins": [], "bundles": [] })))
    }

    fn handle_machines(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            ("service.machines", "list") => {
                if let Some(message) = self
                    .failing
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get("machines_list")
                    .cloned()
                {
                    return Err(HostError::new("failed", message));
                }
                let machines = self.machines.lock().unwrap_or_else(|e| e.into_inner());
                match machines.clone() {
                    Some(list) => Ok(json!({ "machines": list })),
                    None => Err(HostError::new("service_not_found", "service.machines.list")),
                }
            }
            ("service.dyna_machine_tools", "list_room_eligibility") => {
                let room_id = input["room_id"].as_str().unwrap_or_default();
                let ids = self
                    .machine_eligibility
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(room_id)
                    .cloned()
                    .unwrap_or_default();
                Ok(json!({ "enrollment_ids": ids }))
            }
            ("service.dyna_machine_tools", "set_room_eligibility") => {
                self.record(service, method, input.clone())?;
                let room_id = input["room_id"].as_str().unwrap_or_default().to_owned();
                let enrollment_id = input["enrollment_id"].as_str().unwrap_or_default().to_owned();
                let eligible = input["eligible"].as_bool().unwrap_or(false);
                let mut map = self
                    .machine_eligibility
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let entry = map.entry(room_id).or_default();
                if eligible {
                    if !entry.contains(&enrollment_id) {
                        entry.push(enrollment_id);
                    }
                } else {
                    entry.retain(|id| id != &enrollment_id);
                }
                Ok(json!({ "ok": true }))
            }
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            ("service.dyna_profiles", "list") => {
                Ok(json!({ "profiles": self.profile_list()? }))
            }
            (ROOMS_SERVICE, "create_room") => {
                let room = json!({ "id": "r9", "name": input["name"], "paused": false });
                self.record(service, method, input)?;
                let mut rooms = self.room_list();
                rooms.as_array_mut().unwrap().push(room.clone());
                *self.rooms.lock().unwrap_or_else(|e| e.into_inner()) = Some(rooms);
                Ok(json!({ "room": room, "root_session": { "id": "s9" } }))
            }
            (services::UI, "register_keybindings") => {
                self.record(service, method, input)?;
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::KERNEL_CONTROL, "status") => self.kernel_status_call(),
            (dyna_marketplace::SERVICE, "refresh") => self.marketplace_refresh_call(&input),
            (services::RUNTIMES, "list") => {
                let runtimes = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
                Ok(runtimes
                    .clone()
                    .unwrap_or_else(|| json!({ "runtimes": [], "default_runtime_id": "local" })))
            }
            (services::RUNTIMES, "set_default") => {
                self.record(service, method, input)?;
                Ok(json!({ "ok": true }))
            }
            (ROOMS_SERVICE, "list_rooms") => Ok(json!({ "rooms": self.room_list() })),
            (ROOMS_SERVICE, "get_room") => self.room(&input["room_id"]),
            (ROOMS_SERVICE, "list_repos") => self.repo_list(input),
            (ROOMS_SERVICE, "register_repo") => self.repo_register(input),
            (ROOMS_SERVICE, "set_repo_pr_events") => self.repo_set_pr_events(input),
            (ROOMS_SERVICE, "unregister_repo") => self.repo_unregister(input),
            ("service.machines" | "service.dyna_machine_tools", m) => {
                self.handle_machines(service, m, input)
            }
            (ROOMS_SERVICE, "list_sessions") => Ok(json!({ "sessions": [
                { "session": { "state": "open" } },
                { "session": { "state": "open" } },
                { "session": { "state": "closed" } },
            ] })),
            (crate::shell::UI_SHELL, m) => self.shell(m, input),
            (ROOMS_SERVICE, m) => {
                self.owner_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((format!("{service}.{m}"), input.clone()));
                Ok(json!({ "forwarded": m, "echo": input }))
            }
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
fn ui_action_and_get_selection_work() {
    let host = FakeHost::default();
    let req = action_req("ui.select_room", json!({ "room_id": "r1" }));

    let ok_meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    let res: UiActionRes = decode(block_on(api::dispatch(&host, ok_meta, req)).unwrap()).unwrap();
    assert!(res.ok);

    let sel = selection(&host);
    assert_eq!(sel.active_room_id.as_deref(), Some("r1"));
}

fn selection(host: &FakeHost) -> UiSelection {
    let meta = CallMeta {
        service: SERVICE,
        method: "get_selection",
    };
    decode(block_on(api::dispatch(host, meta, Value::Null)).unwrap()).unwrap()
}

#[test]
fn navigation_actions_persist_selection_and_emit_ui_updated() {
    let host = FakeHost::default();
    let ui_meta = CallMeta {
        service: SERVICE,
        method: "ui_action",
    };

    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            ui_meta,
            action_req(
                "ui.select_session",
                json!({ "room_id": "r1", "session_id": "s1" }),
            ),
        ))
        .unwrap(),
    )
    .unwrap();
    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            ui_meta,
            action_req("ui.set_depth_filter", json!({ "depth": "root" })),
        ))
        .unwrap(),
    )
    .unwrap();

    let sel = selection(&host);
    assert_eq!(sel.active_room_id.as_deref(), Some("r1"));
    assert_eq!(sel.active_session_id.as_deref(), Some("s1"));
    assert_eq!(sel.feed_depth_filter, "root");

    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            ui_meta,
            action_req("ui.select_room", json!({ "room_id": "r2" })),
        ))
        .unwrap(),
    )
    .unwrap();
    let sel2 = selection(&host);
    assert_eq!(sel2.active_room_id.as_deref(), Some("r2"));
    assert_eq!(sel2.active_session_id, None);
    assert_eq!(sel2.feed_depth_filter, "root");

    let events = host.events.lock().unwrap().clone();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|(t, _)| t == topics::UI_UPDATED));
}

#[test]
fn actions_of_other_plugins_are_not_routed_here() {
    let host = FakeHost::default();
    for action_id in ["rooms.set_paused", "ops.decide", "nope.unknown"] {
        let meta = CallMeta {
            service: SERVICE,
            method: "ui_action",
        };
        let res: UiActionRes =
            decode(block_on(api::dispatch(&host, meta, action_req(action_id, json!({})))).unwrap())
                .unwrap();
        assert!(!res.ok, "{action_id}");
        assert!(res.message.unwrap().contains("unknown action"));
    }
    assert!(host.owner_calls.lock().unwrap().is_empty());
}

#[test]
fn select_actions_reject_unknown_rooms_without_changing_selection() {
    let host = FakeHost::default();
    let meta = || CallMeta {
        service: SERVICE,
        method: "ui_action",
    };
    for (action, payload) in [
        ("ui.select_room", json!({ "room_id": "ghost" })),
        (
            "ui.select_session",
            json!({ "room_id": "ghost", "session_id": "s1" }),
        ),
    ] {
        let res: UiActionRes =
            decode(block_on(api::dispatch(&host, meta(), action_req(action, payload))).unwrap())
                .unwrap();
        assert!(!res.ok, "{action}");
        assert!(res.message.unwrap().contains("unknown room"));
    }
    assert!(host.events.lock().unwrap().is_empty());
    assert!(host.kv.lock().unwrap().is_empty());
}

#[test]
fn get_selection_defaults_to_first_room_and_persists_it() {
    let host = FakeHost::default();
    let first = selection(&host);
    assert_eq!(first.active_room_id.as_deref(), Some("r1"));
    let stored = block_on(store::get_selection(&host)).unwrap();
    assert_eq!(stored.active_room_id.as_deref(), Some("r1"));
    assert_eq!(selection(&host).active_room_id.as_deref(), Some("r1"));
}

mod new_room;
mod paused_rooms;
mod plugins;
mod rail;
mod settings;
mod settings_room_machines;
mod settings_room_repos;
mod settings_rooms;
