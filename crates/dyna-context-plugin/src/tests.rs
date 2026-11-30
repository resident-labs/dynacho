use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvGetRes,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{
    ID, SERVICE, SERVICE_MODEL_POOL, SERVICE_RESPONSIBILITIES, SERVICE_ROOMS, TOOL_CONTEXT_SHOW,
};
use crate::models::{
    ContextConfig, ProfileEntry, SetProfilesReq, ShowReq, ShowRes, SystemPromptPayload,
};

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    now: i64,
    room_id: Option<String>,
    sessions: Option<Value>,
    holds: Option<Value>,
    accounts: Option<Value>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            (SERVICE_ROOMS, "get_session_room") => match &self.room_id {
                Some(id) => Ok(json!({ "room_id": id })),
                None => Err(HostError::new("service_not_found", "no rooms")),
            },
            (SERVICE_ROOMS, "list_sessions") => self
                .sessions
                .clone()
                .ok_or_else(|| HostError::new("service_not_found", "no rooms")),
            (SERVICE_RESPONSIBILITIES, "list") => self
                .holds
                .clone()
                .ok_or_else(|| HostError::new("service_not_found", "no responsibilities")),
            (SERVICE_MODEL_POOL, "list_accounts") => self
                .accounts
                .clone()
                .ok_or_else(|| HostError::new("service_not_found", "no model pool")),
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let (value, version) = self
            .kv
            .lock()
            .unwrap()
            .get(&(req.namespace, req.key))
            .map_or((None, 0), |(v, ver)| (Some(v.clone()), *ver));
        encode(&KvGetRes { value, version })
    }

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let req: KvBatchReq = decode(input)?;
        let mut guard = self.kv.lock().unwrap();
        let mut versions = Vec::new();
        for op in req.ops {
            let KvBatchOp::Put {
                namespace,
                key,
                value,
                expected_version,
            } = op
            else {
                continue;
            };
            let cur = guard
                .get(&(namespace.clone(), key.clone()))
                .map_or(0, |(_, v)| *v);
            if let Some(exp) = expected_version
                && exp != cur
            {
                return encode(&KvBatchRes {
                    applied: false,
                    versions: Vec::new(),
                    conflicts: vec![KvConflict {
                        namespace,
                        key,
                        expected_version: exp,
                        actual_version: cur,
                    }],
                });
            }
            guard.insert((namespace, key), (value, cur + 1));
            versions.push(cur + 1);
        }
        encode(&KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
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

    fn now_secs(&self) -> i64 {
        self.now
    }
}

fn sample_sessions(count: usize, parent_depth: usize) -> Value {
    let mut sessions = vec![json!({
        "depth": parent_depth,
        "session": {
            "id": "ses_root",
            "name": "root",
            "parent": null,
            "profile": "neon",
            "state": "working"
        }
    })];
    for idx in 1..=count {
        sessions.push(json!({
            "depth": parent_depth + 1,
            "session": {
                "id": format!("ses_{idx:02}"),
                "name": format!("worker-{idx:02}"),
                "parent": "ses_root",
                "profile": "sonnet",
                "state": "waiting"
            }
        }));
    }
    sessions.push(json!({
        "depth": parent_depth + 1,
        "session": {
            "id": "ses_closed",
            "name": "worker-closed",
            "parent": "ses_root",
            "profile": "sonnet",
            "state": "closed"
        }
    }));
    json!({ "room_id": "room_1", "sessions": sessions })
}

#[test]
fn caller_policy_enforces_every_method_and_excludes_dyna_link() {
    let policy = api::caller_policy();
    for method in ["set_profiles", "set_config", "show", "invoke_tool"] {
        assert!(policy.check(None, method).is_err());
        assert!(policy.check(Some("evil.plugin"), method).is_err());
    }
    assert!(policy.check(Some("dyna.owner"), "set_profiles").is_ok());
    assert!(policy.check(Some("dyna.rooms"), "set_config").is_ok());
    assert!(policy.check(Some("nacho.tools.core"), "set_config").is_err());
    assert!(policy.check(Some("dyna.link"), "show").is_err());
    assert!(policy.check(Some("dyna.context"), "show").is_ok());
    assert!(policy.check(Some("nacho.durable-loop"), "invoke_tool").is_ok());
    assert!(policy.check(Some("dyna.owner"), "invoke_tool").is_err());
}

fn seed_profiles_and_config(host: &FakeHost) {
    let _ = block_on(api::dispatch(
        host,
        Some("dyna.owner"),
        SERVICE,
        "set_profiles",
        encode(&SetProfilesReq {
            profiles: vec![ProfileEntry {
                name: "neon".to_owned(),
                taste: 10,
                diagnostics: 10,
                intelligence: 10,
                cost: 6,
                max_concurrent: Some(4),
                note: None,
            }],
        })
        .unwrap(),
    ))
    .unwrap();
    let _ = block_on(api::dispatch(
        host,
        Some("dyna.owner"),
        SERVICE,
        "set_config",
        encode(&ContextConfig {
            owner_utc_offset_minutes: -360,
            time_bucket_minutes: 10,
            max_depth: 3,
        })
        .unwrap(),
    ))
    .unwrap();
}

#[test]
fn system_prompt_renders_all_sections_with_budgets_and_bucketing() {
    let host = FakeHost {
        now: 1_796_027_865,
        room_id: Some("room_1".to_owned()),
        sessions: Some(sample_sessions(10, 0)),
        holds: Some(json!({
            "holds": [
                { "id": "t1", "kind": "turn" },
                { "id": "g1", "kind": "goal" },
                { "id": "pr_42", "kind": "pr" }
            ]
        })),
        accounts: Some(json!([
            { "id": "a2", "label": "Claude 4", "state": "active", "window_label": "weekly", "used_percent": 18.0, "elapsed_percent": 50.0, "idle": true },
            { "id": "a1", "label": "Claude 3", "state": "active", "window_label": "weekly", "used_percent": 57.0, "elapsed_percent": 40.0, "idle": false },
            { "id": "a3", "label": "z.ai 1", "state": "active", "window_label": "5-hour", "used_percent": 22.0, "elapsed_percent": 20.0, "idle": false }
        ])),
        ..FakeHost::default()
    };
    seed_profiles_and_config(&host);

    let payload = encode(&SystemPromptPayload {
        session_id: "ses_root".to_owned(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(api::on_system_prompt(&host, payload)).unwrap()).unwrap();
    assert_eq!(out.sections.len(), 1);
    assert_eq!(out.sections[0].plugin_id, ID);
    let text = &out.sections[0].text;
    assert!(text.contains("<external_dyna_children>"));
    assert!(text.contains("2 more: context_show"));
    assert!(!text.contains("worker-closed"));
    assert!(text.contains("<external_dyna_holds>You still hold: goal g1, pr pr_42.</external_dyna_holds>"));
    assert!(!text.contains("turn t1"));
    assert!(text.contains("neon: taste 10, diagnostics 10, intelligence 10, cost 6; max concurrent 4"));
    let active_pos = text.find("Claude 3: weekly 50% ahead").unwrap();
    let on_pos = text.find("z.ai 1: 5-hour 20% on").unwrap();
    let idle_pos = text.find("Claude 4: weekly 10% under (idle)").unwrap();
    assert!(active_pos < idle_pos && on_pos < idle_pos);
    assert!(text.contains("<external_dyna_time>Current time: 2026-11-30 08:30 UTC (02:30 owner time).</external_dyna_time>"));
}

#[test]
fn depth_limit_replaces_profile_catalog() {
    let host = FakeHost {
        now: 1_796_027_800,
        room_id: Some("room_1".to_owned()),
        sessions: Some(sample_sessions(0, 3)),
        ..FakeHost::default()
    };
    let _ = block_on(api::dispatch(
        &host,
        Some("dyna.owner"),
        SERVICE,
        "set_config",
        encode(&ContextConfig {
            owner_utc_offset_minutes: 0,
            time_bucket_minutes: 10,
            max_depth: 3,
        })
        .unwrap(),
    ))
    .unwrap();

    let out: ShowRes = decode(
        block_on(api::dispatch(
            &host,
            Some("dyna.context"),
            SERVICE,
            "show",
            encode(&ShowReq {
                session_id: "ses_root".to_owned(),
                section: Some("dyna_profiles".to_owned()),
            })
            .unwrap(),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(out.sections.len(), 1);
    assert!(out.sections[0].content.contains("depth limit reached (3/3)"));
}

#[test]
fn degrades_cleanly_when_optional_services_are_absent_and_context_show_is_untruncated() {
    let minimal = FakeHost {
        now: 1_796_027_800,
        ..FakeHost::default()
    };
    let payload = encode(&SystemPromptPayload {
        session_id: "ses_root".to_owned(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(api::on_system_prompt(&minimal, payload)).unwrap()).unwrap();
    assert_eq!(out.sections.len(), 1);
    assert!(out.sections[0].text.contains("<external_dyna_time>"));
    assert!(!out.sections[0].text.contains("<external_dyna_children>"));

    let full = FakeHost {
        now: 1_796_027_800,
        room_id: Some("room_1".to_owned()),
        sessions: Some(sample_sessions(10, 0)),
        ..FakeHost::default()
    };
    let tool_res: InvokeToolRes = decode(
        block_on(api::dispatch(
            &full,
            Some("nacho.tools.core"),
            SERVICE,
            "invoke_tool",
            encode(&InvokeToolReq {
                session_id: "ses_root".to_owned(),
                tool_name: TOOL_CONTEXT_SHOW.to_owned(),
                arguments: json!({ "section": "dyna_children" }),
            })
            .unwrap(),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(tool_res.ok);
    assert!(tool_res.output.contains("worker-10: sonnet, waiting"));
    assert!(!tool_res.output.contains("more: context_show"));
}
