#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiNode, UiSurface, UiTone};
use serde_json::{Value, json};

use crate::api;
use crate::home::{ACTION_REFRESH_CLUSTER, HOME_PROVIDER_ID, SLOT_HOME};
use crate::host::{Gate, Host, HostError, HostFuture, decode};
use crate::manifest::{ID, SERVICE, UI_SHELL};

#[derive(Default)]
struct HomeTestHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    http_replies: Mutex<Vec<(String, String, HttpResponse)>>,
    http_calls: Mutex<Vec<HttpRequest>>,
    shell_calls: Mutex<Vec<(String, Value)>>,
    events: Mutex<Vec<(String, Value)>>,
}

impl HomeTestHost {
    fn set_http_json(&self, method: &str, url_contains: &str, status: u16, body: Value) {
        let mut replies = self.http_replies.lock().unwrap();
        replies.retain(|(m, pat, _)| !(m == method && pat == url_contains));
        replies.push((
            method.to_owned(),
            url_contains.to_owned(),
            HttpResponse {
                status,
                headers: BTreeMap::new(),
                body: body.to_string(),
            },
        ));
    }

    fn handle_http(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = decode(input)?;
        self.http_calls.lock().unwrap().push(req.clone());
        let replies = self.http_replies.lock().unwrap();
        let resp = replies
            .iter()
            .rev()
            .find(|(m, pat, _)| m == &req.method && req.url.ends_with(pat.as_str()))
            .map(|(_, _, resp)| resp.clone())
            .unwrap_or(HttpResponse {
                status: 404,
                headers: BTreeMap::new(),
                body: json!({ "type": "error", "error": "not found" }).to_string(),
            });
        Ok(serde_json::to_value(resp).unwrap())
    }
}

impl Host for HomeTestHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = match (service, method) {
            (services::STORAGE, "kv_get") => {
                let req: KvGetReq = decode(input).unwrap();
                let val = self.store.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                Ok(json!({ "value": val }))
            }
            (services::STORAGE, "kv_put") => {
                let req: KvPutReq = decode(input).unwrap();
                self.store.lock().unwrap().insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_delete") => {
                let req: KvDeleteReq = decode(input).unwrap();
                self.store.lock().unwrap().remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_list") => Ok(json!({ "entries": [] })),
            (services::RUNTIMES, "register" | "unregister")
            | (services::TIMER, "schedule" | "cancel") => Ok(Value::Null),
            (UI_SHELL, "register_slot_provider" | "unregister_plugin") => {
                self.shell_calls.lock().unwrap().push((method.to_owned(), input));
                Ok(Value::Null)
            }
            (services::HTTP, "request") => self.handle_http(input),
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        };
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.events.lock().unwrap().push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
    }

    fn log(&self, _level: &str, _message: &str) {}
}

async fn configure_incus(host: &HomeTestHost, gate: &Gate) {
    let _ = api::dispatch(
        host,
        gate,
        SERVICE,
        "configure",
        json!({
            "endpoint": "http://127.0.0.1:8443",
            "image": "ubuntu:24.04",
            "max_concurrent": 8,
        }),
    )
    .await
    .unwrap();
}

fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
    match node {
        UiNode::RichText { value, .. } | UiNode::Text { value, .. } => out.push(value.clone()),
        UiNode::Badge { label, .. } => out.push(format!("badge:{label}")),
        UiNode::Progress { value, max, label } => {
            out.push(format!(
                "progress:{}:{value}/{max}",
                label.as_deref().unwrap_or("")
            ));
        }
        UiNode::StatusDot { tone, .. } => out.push(format!("dot:{tone:?}")),
        UiNode::ActionButton { action_id, label, .. } => {
            out.push(format!(
                "action:{action_id}:{}",
                label.as_deref().unwrap_or("")
            ));
        }
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                collect_texts(child, out);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn mount_registers_home_slot_and_hides_when_unconfigured() {
    let host = HomeTestHost::default();
    let gate = Gate::default();
    api::mount(&host).await.unwrap();

    let shell_calls = host.shell_calls.lock().unwrap().clone();
    assert!(shell_calls.iter().any(|(m, v)| {
        m == "register_slot_provider"
            && v["id"] == HOME_PROVIDER_ID
            && v["slot"] == SLOT_HOME
            && v["plugin_id"] == ID
            && v["service"] == SERVICE
    }));

    let err = api::dispatch(&host, &gate, SERVICE, "render_ui", json!({ "slot": SLOT_HOME }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "unconfigured");

    api::unmount(&host).await.unwrap();
    let shell_calls = host.shell_calls.lock().unwrap().clone();
    assert!(shell_calls.iter().any(|(m, v)| {
        m == "unregister_plugin" && v["plugin_id"] == ID
    }));
}

fn seed_cluster_members(host: &HomeTestHost) {
    host.set_http_json(
        "GET",
        "/1.0/cluster/members?recursion=1",
        200,
        json!({
            "type": "sync",
            "metadata": [
                {
                    "server_name": "node-standby",
                    "status": "Offline",
                    "message": "Unreachable",
                    "database": false,
                    "roles": ["database-standby"],
                    "architecture": "x86_64"
                },
                {
                    "server_name": "node-db",
                    "status": "Online",
                    "message": "Fully operational",
                    "database": true,
                    "roles": ["database"],
                    "architecture": "x86_64"
                },
                {
                    "server_name": "node-leader",
                    "status": "Online",
                    "message": "Fully operational",
                    "database": true,
                    "roles": ["database", "database-leader"],
                    "architecture": "x86_64"
                }
            ]
        }),
    );
}

fn seed_cluster_resources(host: &HomeTestHost) {
    host.set_http_json(
        "GET",
        "/1.0/resources?target=node-leader",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "cpu": { "total": 16, "architecture": "x86_64" },
                "memory": { "used": 25769803776_u64, "total": 68719476736_u64 }
            }
        }),
    );
    host.set_http_json(
        "GET",
        "/1.0/resources?target=node-db",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "cpu": { "total": 8, "architecture": "x86_64" },
                "memory": { "used": 0, "total": 0 }
            }
        }),
    );
    host.set_http_json(
        "GET",
        "/1.0/cluster/members/node-db/state",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "sysinfo": {
                    "total_ram": 34359738368_u64,
                    "free_ram": 17179869184_u64
                }
            }
        }),
    );
    host.set_http_json(
        "GET",
        "/1.0/instances?recursion=1",
        200,
        json!({
            "type": "sync",
            "metadata": [
                { "name": "box-1", "status": "Running", "type": "container", "location": "node-leader" },
                { "name": "box-2", "status": "Running", "type": "container", "location": "node-leader" },
                { "name": "box-3", "status": "Running", "type": "container", "location": "node-db" },
                { "name": "box-4", "status": "Stopped", "type": "container", "location": "node-db" }
            ]
        }),
    );
}

fn seed_standalone(host: &HomeTestHost) {
    host.set_http_json(
        "GET",
        "/1.0/cluster/members?recursion=1",
        400,
        json!({ "type": "error", "error": "Server isn't part of a cluster" }),
    );
    host.set_http_json(
        "GET",
        "/1.0",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "environment": { "server_name": "hermeslab", "architecture": "x86_64" }
            }
        }),
    );
    host.set_http_json(
        "GET",
        "/1.0/resources",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "cpu": { "total": 12, "architecture": "x86_64" },
                "memory": { "used": 1073741824_u64, "total": 1610612736_u64 }
            }
        }),
    );
    host.set_http_json(
        "GET",
        "/1.0/instances?recursion=1",
        200,
        json!({
            "type": "sync",
            "metadata": [
                { "name": "box-1", "status": "Running", "type": "container", "location": "none" }
            ]
        }),
    );
}

async fn render_home_items(host: &HomeTestHost, gate: &Gate) -> Vec<String> {
    let surface: UiSurface = decode(
        api::dispatch(host, gate, SERVICE, "render_ui", json!({ "slot": SLOT_HOME }))
            .await
            .unwrap(),
    )
    .unwrap();
    let mut items = Vec::new();
    collect_texts(&surface.root, &mut items);
    items
}

#[tokio::test]
async fn refresh_cluster_caches_snapshot_and_renders_cluster_card() {
    let host = HomeTestHost::default();
    let gate = Gate::default();
    configure_incus(&host, &gate).await;

    let initial_items = render_home_items(&host, &gate).await;
    assert!(initial_items.iter().any(|s| s == "INCUS CLUSTER"));
    assert!(initial_items.iter().any(|s| s == "Cluster stats not loaded yet"));
    assert!(initial_items.iter().any(|s| s == "action:refresh_cluster:Refresh"));

    seed_cluster_members(&host);
    seed_cluster_resources(&host);

    let action_res: UiActionRes = decode(
        api::dispatch(
            &host,
            &gate,
            SERVICE,
            "ui_action",
            serde_json::to_value(UiActionReq {
                surface_id: HOME_PROVIDER_ID.to_owned(),
                plugin_id: ID.to_owned(),
                service: SERVICE.to_owned(),
                action_id: ACTION_REFRESH_CLUSTER.to_owned(),
                payload: json!({}),
            })
            .unwrap(),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(action_res.ok);

    let http_count_before_render = host.http_calls.lock().unwrap().len();
    let items = render_home_items(&host, &gate).await;
    assert_eq!(host.http_calls.lock().unwrap().len(), http_count_before_render);

    for expected in [
        "2 nodes online · 3 running",
        "node-leader",
        "badge:leader",
        "2 containers",
        "16 CPU cores · x86_64",
        "progress:RAM (GiB):24/64",
        "node-db",
        "badge:database",
        "1 container",
        "progress:RAM (GiB):16/32",
        "node-standby",
        "badge:standby",
        "Offline · Unreachable",
    ] {
        assert!(items.iter().any(|s| s == expected), "missing {expected}");
    }
    assert!(items.iter().any(|s| s == &format!("dot:{:?}", UiTone::Success)));
    assert!(items.iter().any(|s| s == &format!("dot:{:?}", UiTone::Danger)));

    let leader_idx = items.iter().position(|s| s == "node-leader").unwrap();
    let db_idx = items.iter().position(|s| s == "node-db").unwrap();
    let standby_idx = items.iter().position(|s| s == "node-standby").unwrap();
    assert!(leader_idx < db_idx && db_idx < standby_idx);
}

#[tokio::test]
async fn standalone_incus_falls_back_to_single_node_and_disconnect_hides_card() {
    let host = HomeTestHost::default();
    let gate = Gate::default();
    configure_incus(&host, &gate).await;
    seed_standalone(&host);

    let res: UiActionRes = decode(
        api::dispatch(&host, &gate, SERVICE, "refresh_cluster", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(res.ok);

    let items = render_home_items(&host, &gate).await;
    assert!(items.iter().any(|s| s == "1 node online · 1 running"));
    assert!(items.iter().any(|s| s == "hermeslab"));
    assert!(items.iter().any(|s| s == "12 CPU cores · x86_64"));
    assert!(items.iter().any(|s| s == "progress:RAM (MiB):1024/1536"));

    let _ = api::dispatch(&host, &gate, SERVICE, "disconnect", json!({}))
        .await
        .unwrap();
    let err = api::dispatch(&host, &gate, SERVICE, "render_ui", json!({ "slot": SLOT_HOME }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "unconfigured");
}
