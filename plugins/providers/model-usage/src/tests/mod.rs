#![allow(clippy::unwrap_used, clippy::too_many_lines)]

mod providers;
mod settings_ui;
mod vibe_and_tools;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvListReq, KvPutReq};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiNode, UiSurface};
use serde_json::{Value, json};

use crate::api::{self, AppState};
use crate::home_card;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    FAILED_RECHECK_DELAY_SECS, PRESET_BALANCED_SECS, PRESET_BATTERY_SAVER_SECS,
    PRESET_PERFORMANCE_SECS, SERVICE, TOPIC_POLL, UI_SHELL,
};
use crate::model::{
    PollingPreset, UsageProviderKind, UsageSettings, UsageSourceConfig, UsageSourceMode,
};
use crate::poller;

pub(crate) struct MockHost {
    pub now: Mutex<i64>,
    pub kv: Mutex<BTreeMap<String, Value>>,
    pub http_requests: Mutex<Vec<HttpRequest>>,
    pub http_responses: Mutex<VecDeque<Result<HttpResponse, HostError>>>,
    pub timer_schedules: Mutex<Vec<Value>>,
    pub shell_calls: Mutex<Vec<(String, Value)>>,
    pub tool_calls: Mutex<Vec<(String, Value)>>,
    pub events: Mutex<Vec<(String, Value)>>,
}

impl MockHost {
    pub(crate) fn new(now: i64) -> Self {
        Self {
            now: Mutex::new(now),
            kv: Mutex::new(BTreeMap::new()),
            http_requests: Mutex::new(Vec::new()),
            http_responses: Mutex::new(VecDeque::new()),
            timer_schedules: Mutex::new(Vec::new()),
            shell_calls: Mutex::new(Vec::new()),
            tool_calls: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn push_http(&self, status: u16, body: impl Into<String>) {
        self.http_responses.lock().unwrap().push_back(Ok(HttpResponse {
            status,
            headers: BTreeMap::new(),
            body: body.into(),
        }));
    }

    pub(crate) fn push_http_err(&self, message: &str) {
        self.http_responses
            .lock()
            .unwrap()
            .push_back(Err(HostError::new("http_err", message)));
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut kv = self.kv.lock().unwrap();
        match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(input).unwrap();
                let key = format!("{}:{}", req.namespace, req.key);
                Ok(json!({ "value": kv.get(&key).cloned() }))
            }
            "kv_put" => {
                let req: KvPutReq = serde_json::from_value(input).unwrap();
                let key = format!("{}:{}", req.namespace, req.key);
                kv.insert(key, req.value);
                Ok(Value::Null)
            }
            "kv_delete" => {
                let req: KvDeleteReq = serde_json::from_value(input).unwrap();
                let key = format!("{}:{}", req.namespace, req.key);
                kv.remove(&key);
                Ok(Value::Null)
            }
            "kv_list" => {
                let req: KvListReq = serde_json::from_value(input).unwrap();
                let ns_prefix = format!("{}:", req.namespace);
                let full_prefix = format!("{ns_prefix}{}", req.prefix);
                let entries: Vec<Value> = kv
                    .iter()
                    .filter(|(k, _)| k.starts_with(&full_prefix))
                    .map(|(k, v)| {
                        json!({
                            "key": k.strip_prefix(&ns_prefix).unwrap_or(k),
                            "value": v
                        })
                    })
                    .collect();
                Ok(json!({ "entries": entries }))
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }
}

impl Host for MockHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match service {
                services::STORAGE => self.handle_storage(method, input),
                services::HTTP => {
                    let req: HttpRequest = serde_json::from_value(input).unwrap();
                    self.http_requests.lock().unwrap().push(req);
                    let resp = self
                        .http_responses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| Err(HostError::new("empty", "no mock response")))?;
                    Ok(serde_json::to_value(resp).unwrap())
                }
                services::TIMER => {
                    if method == "schedule" {
                        self.timer_schedules.lock().unwrap().push(input);
                    }
                    Ok(Value::Null)
                }
                services::TOOLS => {
                    self.tool_calls
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), input));
                    Ok(Value::Null)
                }
                UI_SHELL => {
                    self.shell_calls
                        .lock()
                        .unwrap()
                        .push((method.to_owned(), input));
                    Ok(Value::Null)
                }
                _ => Err(HostError::new("unknown_service", service)),
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.events.lock().unwrap().push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
    }

    fn now_secs(&self) -> i64 {
        *self.now.lock().unwrap()
    }
}

pub(crate) fn collect_text(node: &UiNode, out: &mut Vec<String>) {
    match node {
        UiNode::Text { value, .. } | UiNode::RichText { value, .. } => out.push(value.clone()),
        UiNode::Badge { label, .. } => out.push(label.clone()),
        UiNode::Progress {
            label: Some(l),
            value,
            max,
            ..
        } => {
            out.push(format!("{l} ({value}/{max})"));
        }
        UiNode::Box { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. } => {
            for child in children {
                collect_text(child, out);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn mount_registers_home_card_and_schedules_balanced_5m_poll() {
    let host = MockHost::new(1_791_291_600);
    api::mount(&host).await.unwrap();

    let shell = host.shell_calls.lock().unwrap();
    assert!(shell.iter().any(|(m, v)| {
        m == "register_slot_provider"
            && v["slot"] == home_card::SLOT_HOME
            && v["priority"] == home_card::PRIORITY
    }));

    let timers = host.timer_schedules.lock().unwrap();
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0]["delay_ms"], PRESET_BALANCED_SECS * 1000);
    assert_eq!(timers[0]["topic"], TOPIC_POLL);
}

#[tokio::test]
async fn polling_presets_match_t3code_intervals_and_failed_recheck_is_30s() {
    let host = MockHost::new(1_791_291_600);
    let state = AppState::default();

    for (preset, expected_secs) in [
        (PollingPreset::Performance, PRESET_PERFORMANCE_SECS),
        (PollingPreset::Balanced, PRESET_BALANCED_SECS),
        (PollingPreset::BatterySaver, PRESET_BATTERY_SAVER_SECS),
    ] {
        let out = api::dispatch(
            &host,
            &state,
            SERVICE,
            "set_settings",
            serde_json::to_value(UsageSettings {
                preset,
                poll_interval_secs: 0,
            })
            .unwrap(),
        )
        .await
        .unwrap();
        let saved: UsageSettings = serde_json::from_value(out).unwrap();
        assert_eq!(saved.effective_interval_secs(), expected_secs);
        let last_timer = host.timer_schedules.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last_timer["delay_ms"], expected_secs * 1000);
    }

    let _ = api::dispatch(
        &host,
        &state,
        SERVICE,
        "set_settings",
        serde_json::to_value(UsageSettings::default()).unwrap(),
    )
    .await
    .unwrap();

    let source = UsageSourceConfig {
        id: "go-1".to_owned(),
        label: "OpenCode Go 1".to_owned(),
        kind: UsageProviderKind::OpenCodeGo,
        enabled: true,
        mode: UsageSourceMode::Poll,
        endpoint: None,
        token: None,
        api_key: Some("secret-go-key".to_owned()),
        workspace_id: None,
        directory: None,
        plan: None,
    };
    let _ = api::dispatch(
        &host,
        &state,
        SERVICE,
        "add_source",
        serde_json::to_value(&source).unwrap(),
    )
    .await
    .unwrap();

    let listed = api::dispatch(&host, &state, SERVICE, "list_sources", Value::Null)
        .await
        .unwrap();
    let listed_str = listed.to_string();
    assert!(!listed_str.contains("secret-go-key"));
    assert_eq!(listed["sources"][0]["has_credentials"], true);

    host.push_http(
        200,
        json!({"usage": {
            "rolling": {"percent": 25, "resetsAt": "2026-10-06T16:00:00Z"},
            "weekly": {"percent": 10, "resetsAt": "2026-10-13T12:00:00Z"},
            "monthly": {"percent": 5, "resetsAt": "2026-11-01T00:00:00Z"}
        }})
        .to_string(),
    );
    poller::on_event(&host, &state.gate, TOPIC_POLL).await;
    let last_timer = host.timer_schedules.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last_timer["delay_ms"], PRESET_BALANCED_SECS * 1000);

    host.push_http_err("timeout");
    poller::on_event(&host, &state.gate, TOPIC_POLL).await;
    let last_timer = host.timer_schedules.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last_timer["delay_ms"], FAILED_RECHECK_DELAY_SECS * 1000);

    host.push_http_err("still down");
    poller::on_event(&host, &state.gate, TOPIC_POLL).await;
    let last_timer = host.timer_schedules.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last_timer["delay_ms"], FAILED_RECHECK_DELAY_SECS * 1000);

    let snap = api::dispatch(&host, &state, SERVICE, "get_snapshot", Value::Null)
        .await
        .unwrap();
    let windows = snap["sources"][0]["accounts"][0]["windows"]
        .as_array()
        .unwrap();
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0]["used_percent"], 25.0);
    assert_eq!(
        snap["sources"][0]["accounts"][0]["unavailable"]["reason"],
        "probe_failed"
    );

    let mut disabled = source.clone();
    disabled.enabled = false;
    let _ = api::dispatch(
        &host,
        &state,
        SERVICE,
        "update_source",
        serde_json::to_value(&disabled).unwrap(),
    )
    .await
    .unwrap();
    let after_disable = api::dispatch(&host, &state, SERVICE, "get_snapshot", Value::Null)
        .await
        .unwrap();
    assert!(after_disable["sources"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn home_card_renders_empty_and_populated_states_and_handles_refresh() {
    let host = MockHost::new(1_791_291_600);
    let state = AppState::default();

    let empty_val = api::dispatch(
        &host,
        &state,
        SERVICE,
        "render_ui",
        json!({ "slot": home_card::SLOT_HOME }),
    )
    .await
    .unwrap();
    let empty_surface: UiSurface = serde_json::from_value(empty_val).unwrap();
    let mut empty_texts = Vec::new();
    collect_text(&empty_surface.root, &mut empty_texts);
    assert!(empty_texts.iter().any(|t| t == "MODEL USAGE"));
    assert!(empty_texts.iter().any(|t| t == "No usage sources configured"));

    let _ = api::dispatch(
        &host,
        &state,
        SERVICE,
        "add_source",
        serde_json::to_value(UsageSourceConfig {
            id: "claude-1".to_owned(),
            label: "Claude 1".to_owned(),
            kind: UsageProviderKind::Claude,
            enabled: true,
            mode: UsageSourceMode::Poll,
            endpoint: None,
            token: Some("tok-claude".to_owned()),
            api_key: None,
            workspace_id: None,
            directory: None,
            plan: Some("Max".to_owned()),
        })
        .unwrap(),
    )
    .await
    .unwrap();

    host.push_http(
        200,
        json!({
            "five_hour": {"utilization": 42.0, "resets_at": "2026-10-06T16:00:00Z"},
            "seven_day": {"utilization": 100.0, "resets_at": "2026-10-13T12:00:00Z"}
        })
        .to_string(),
    );

    let act_out = api::dispatch(
        &host,
        &state,
        SERVICE,
        "ui_action",
        serde_json::to_value(UiActionReq {
            surface_id: home_card::PROVIDER_ID.to_owned(),
            plugin_id: crate::manifest::ID.to_owned(),
            service: SERVICE.to_owned(),
            action_id: home_card::ACTION_REFRESH.to_owned(),
            payload: json!({}),
        })
        .unwrap(),
    )
    .await
    .unwrap();
    let act_res: UiActionRes = serde_json::from_value(act_out).unwrap();
    assert!(act_res.ok);

    let pop_val = api::dispatch(
        &host,
        &state,
        SERVICE,
        "render_ui",
        json!({ "slot": home_card::SLOT_HOME }),
    )
    .await
    .unwrap();
    let pop_surface: UiSurface = serde_json::from_value(pop_val).unwrap();
    let mut pop_texts = Vec::new();
    collect_text(&pop_surface.root, &mut pop_texts);
    assert!(pop_texts.iter().any(|t| t == "Claude 1"));
    assert!(pop_texts.iter().any(|t| t == "Spent"));
    assert!(pop_texts.iter().any(|t| t.contains("Session")));
    assert!(pop_texts.iter().any(|t| t.contains("Weekly · limit reached")));

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for t in &pop_texts {
        *counts.entry(t.as_str()).or_default() += 1;
    }
    assert_eq!(counts.get("MODEL USAGE"), Some(&1));
}

#[tokio::test]
async fn refresh_emits_refresh_requested_before_poll_and_force_on_401() {
    let host = MockHost::new(1_700_000_000);
    let state = AppState::default();
    api::dispatch(
        &host,
        &state,
        SERVICE,
        "add_source",
        json!({
            "id": "account:claude-code:c1",
            "label": "Claude 1",
            "kind": "claude",
            "token": "expired-tok"
        }),
    )
    .await
    .unwrap();
    host.push_http(401, json!({ "error": "expired" }).to_string());
    host.events.lock().unwrap().clear();

    api::dispatch(&host, &state, SERVICE, "refresh", json!({}))
        .await
        .unwrap();

    let refresh_events: Vec<Value> = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, _)| t == crate::manifest::TOPIC_REFRESH_REQUESTED)
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(refresh_events.len(), 2);
    assert_eq!(refresh_events[0]["source_id"], Value::Null);
    assert_eq!(refresh_events[0]["force"], false);
    assert_eq!(refresh_events[1]["source_id"], "account:claude-code:c1");
    assert_eq!(refresh_events[1]["force"], true);
}

#[tokio::test]
async fn opencode_kinds_accept_canonical_and_alias_names_and_poll_go_with_api_key() {
    let host = MockHost::new(1_700_000_000);
    let state = AppState::default();
    for (id, kind) in [
        ("account:opencode-go:oc-1", "open_code_go"),
        ("manual:opencode-go", "opencode_go"),
        ("manual:opencode-ws-1", "open_code_workspace"),
        ("manual:opencode-ws-2", "opencode_workspace"),
    ] {
        let out = api::dispatch(
            &host,
            &state,
            SERVICE,
            "update_source",
            json!({
                "id": id,
                "label": id,
                "kind": kind,
                "enabled": id == "account:opencode-go:oc-1",
                "api_key": "oc-test-key"
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["id"], id);
    }
    host.push_http(
        200,
        json!({
            "usage": {
                "rolling": { "percent": 12.0, "resetsAt": "2026-12-03T04:00:00Z" },
                "weekly": { "percent": 34.0, "resetsAt": "2026-12-07T00:00:00Z" },
                "monthly": { "percent": 5.0, "resetsAt": "2027-01-01T00:00:00Z" }
            }
        })
        .to_string(),
    );
    let snap = api::dispatch(&host, &state, SERVICE, "refresh", json!({}))
        .await
        .unwrap();
    let sources = snap["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["source_id"], "account:opencode-go:oc-1");
    assert_eq!(sources[0]["kind"], "open_code_go");
    assert_eq!(sources[0]["accounts"][0]["windows"].as_array().unwrap().len(), 3);
}
