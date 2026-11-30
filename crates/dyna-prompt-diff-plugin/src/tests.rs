use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvGetRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, TOPIC_SYSTEM_PROMPT};
use crate::models::{StatusReq, StatusRes};
use crate::{api, handler, store};

const SESSION: &str = "ses_a";
const HEADER: &str = "[System context updated]";

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    sections: Mutex<Vec<SystemPromptSection>>,
    emits: AtomicUsize,
    probes: AtomicUsize,
    reject_batches: AtomicBool,
}

impl FakeHost {
    fn set_sections(&self, sections: &[(&str, &str)]) {
        *self.sections.lock().unwrap() = sections
            .iter()
            .map(|(plugin_id, text)| SystemPromptSection {
                plugin_id: (*plugin_id).to_owned(),
                text: (*text).to_owned(),
            })
            .collect();
    }

    fn baseline(&self, session_id: &str) -> Option<(String, u64)> {
        let guard = self.kv.lock().unwrap();
        let (value, version) =
            guard.get(&(store::NAMESPACE.to_owned(), store::baseline_key(session_id)))?;
        Some((value["text"].as_str().unwrap().to_owned(), *version))
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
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
            let expected = expected_version.unwrap_or(cur);
            if expected != cur || self.reject_batches.load(Ordering::SeqCst) {
                return encode(&KvBatchRes {
                    applied: false,
                    versions: Vec::new(),
                    conflicts: vec![KvConflict {
                        namespace,
                        key,
                        expected_version: expected,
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

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if topic != TOPIC_SYSTEM_PROMPT {
                return Err(HostError::new("unknown_topic", topic));
            }
            let mut payload: SystemPromptPayload = decode(data)?;
            if payload.sections.iter().any(|s| s.plugin_id == ID) {
                self.probes.fetch_add(1, Ordering::SeqCst);
            } else {
                self.emits.fetch_add(1, Ordering::SeqCst);
            }
            let contributed = self.sections.lock().unwrap().clone();
            payload.sections.extend(contributed);
            handler::on_system_prompt(self, encode(&payload)?).await
        })
    }
}

fn emit_prompt(host: &FakeHost) {
    let request = SystemPromptPayload {
        session_id: SESSION.to_owned(),
        sections: Vec::new(),
    };
    block_on(host.emit_intercept(TOPIC_SYSTEM_PROMPT, encode(&request).unwrap())).unwrap();
}

fn pre_model(host: &FakeHost, phase: Option<&str>) -> Value {
    let mut input = json!({
        "session_id": SESSION,
        "turn_id": 7,
        "step": 2,
        "head_system_prompt": "head",
        "append": [],
    });
    if let Some(phase) = phase {
        input["phase"] = json!(phase);
    }
    block_on(handler::on_pre_model(host, input)).unwrap()
}

fn appended(output: &Value) -> Vec<Value> {
    output["append"].as_array().unwrap().clone()
}

#[test]
fn manifest_is_stable() {
    assert_eq!(ID, "dyna.prompt-diff");
    assert_eq!(SERVICE, "service.dyna_prompt_diff");
    assert_eq!(PROVIDES, [SERVICE]);
    assert_eq!(REQUIRES, [services::STORAGE]);
}

#[test]
fn unchanged_prompt_is_a_noop() {
    let host = FakeHost::default();
    host.set_sections(&[
        ("dyna.context", "<time>10:00</time>\n"),
        ("dyna.agents-md", "rules"),
    ]);
    emit_prompt(&host);
    let (stored, version) = host.baseline(SESSION).unwrap();
    assert_eq!(stored, "<time>10:00</time>\nrules");

    let output = pre_model(&host, Some("before_step"));
    assert!(appended(&output).is_empty());
    assert_eq!(host.probes.load(Ordering::SeqCst), 1);
    assert_eq!(host.baseline(SESSION).unwrap().1, version);
}

#[test]
fn changed_section_appends_a_compact_hidden_diff_and_updates_the_baseline() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main\nfiles: a\nfiles: b\nfiles: c")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev\nfiles: a\nfiles: b\nfiles: c")]);

    let output = pre_model(&host, Some("before_step"));
    let messages = appended(&output);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["visible"], json!(false));
    assert_eq!(
        messages[0]["content"],
        json!(format!("{HEADER}\n- branch: main\n+ branch: dev"))
    );
    assert_eq!(
        host.baseline(SESSION).unwrap().0,
        "branch: dev\nfiles: a\nfiles: b\nfiles: c"
    );
}

#[test]
fn full_text_is_sent_when_shorter_than_the_diff() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "one\ntwo\nthree\nfour")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "x")]);

    let messages = appended(&pre_model(&host, None));
    assert_eq!(messages[0]["content"], json!(format!("{HEADER}\nx")));
}

#[test]
fn removing_every_section_still_reports_what_was_removed() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[]);

    let messages = appended(&pre_model(&host, Some("before_step")));
    assert_eq!(
        messages[0]["content"],
        json!(format!("{HEADER}\n- branch: main"))
    );
    assert_eq!(host.baseline(SESSION).unwrap().0, "");
}

#[test]
fn sequential_diffs_run_against_the_last_stored_baseline() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "a\nkeep1\nkeep2\nkeep3")]);
    emit_prompt(&host);

    host.set_sections(&[("dyna.context", "b\nkeep1\nkeep2\nkeep3")]);
    let first = appended(&pre_model(&host, Some("before_step")));
    assert_eq!(first[0]["content"], json!(format!("{HEADER}\n- a\n+ b")));

    host.set_sections(&[("dyna.context", "c\nkeep1\nkeep2\nkeep3")]);
    let second = appended(&pre_model(&host, Some("before_step")));
    assert_eq!(second[0]["content"], json!(format!("{HEADER}\n- b\n+ c")));

    assert!(appended(&pre_model(&host, Some("before_step"))).is_empty());
}

#[test]
fn before_finish_is_ignored_without_emitting_or_writing() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    let (_, version) = host.baseline(SESSION).unwrap();
    host.set_sections(&[("dyna.context", "branch: dev")]);

    let output = pre_model(&host, Some("before_finish"));
    assert!(appended(&output).is_empty());
    assert_eq!(output["phase"], json!("before_finish"));
    assert_eq!(host.probes.load(Ordering::SeqCst), 0);
    assert_eq!(
        host.baseline(SESSION).unwrap(),
        ("branch: main".to_owned(), version)
    );
}

#[test]
fn first_sighting_records_a_baseline_without_appending() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);

    let output = pre_model(&host, Some("before_step"));
    assert!(appended(&output).is_empty());
    assert_eq!(host.baseline(SESSION).unwrap().0, "branch: main");

    host.set_sections(&[("dyna.context", "branch: dev")]);
    let messages = appended(&pre_model(&host, Some("before_step")));
    assert_eq!(messages.len(), 1);
}

#[test]
fn the_probe_emission_does_not_overwrite_the_baseline() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    let before = host.baseline(SESSION).unwrap();

    let probe = SystemPromptPayload {
        session_id: SESSION.to_owned(),
        sections: vec![
            SystemPromptSection {
                plugin_id: ID.to_owned(),
                text: String::new(),
            },
            SystemPromptSection {
                plugin_id: "dyna.context".to_owned(),
                text: "something else".to_owned(),
            },
        ],
    };
    let out: SystemPromptPayload =
        decode(block_on(handler::on_system_prompt(&host, encode(&probe).unwrap())).unwrap())
            .unwrap();
    assert_eq!(out.sections.len(), 2);
    assert_eq!(host.baseline(SESSION).unwrap(), before);

    host.set_sections(&[("dyna.context", "branch: dev")]);
    pre_model(&host, Some("before_step"));
    assert_eq!(host.baseline(SESSION).unwrap().0, "branch: dev");
}

#[test]
fn a_normal_emission_after_compaction_rebaselines_the_thread() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);

    host.set_sections(&[("dyna.context", "branch: dev")]);
    emit_prompt(&host);
    assert_eq!(host.baseline(SESSION).unwrap().0, "branch: dev");

    assert!(appended(&pre_model(&host, Some("before_step"))).is_empty());
}

#[test]
fn the_payload_keeps_other_fields_and_earlier_messages() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev")]);

    let input = json!({
        "session_id": SESSION,
        "turn_id": 7,
        "step": 2,
        "head_system_prompt": "head",
        "append": [{ "content": "earlier", "visible": true }],
    });
    let output = block_on(handler::on_pre_model(&host, input)).unwrap();
    assert_eq!(output["turn_id"], json!(7));
    assert_eq!(output["head_system_prompt"], json!("head"));
    assert!(output.get("phase").is_none());
    let messages = appended(&output);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["content"], json!("earlier"));
    assert_eq!(messages[1]["visible"], json!(false));
}

#[test]
fn a_rejected_write_appends_nothing_and_keeps_the_baseline() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev")]);
    host.reject_batches.store(true, Ordering::SeqCst);

    assert!(appended(&pre_model(&host, Some("before_step"))).is_empty());
    assert_eq!(host.baseline(SESSION).unwrap().0, "branch: main");

    host.reject_batches.store(false, Ordering::SeqCst);
    assert_eq!(appended(&pre_model(&host, Some("before_step"))).len(), 1);
}

#[test]
fn caller_policy_rejects_unknown_callers() {
    let policy = api::caller_policy();
    assert!(policy.check(Some("dyna.owner"), "status").is_ok());
    assert!(policy.check(Some("dyna.unknown"), "status").is_err());
    assert!(policy.check(None, "status").is_err());
    assert!(policy.check(Some("dyna.owner"), "reset").is_err());

    let host = FakeHost::default();
    let input = encode(&StatusReq {
        session_id: SESSION.to_owned(),
    })
    .unwrap();
    let denied = block_on(api::dispatch(
        &host,
        Some("dyna.unknown"),
        SERVICE,
        "status",
        input,
    ))
    .unwrap_err();
    assert_eq!(denied.code, "forbidden");
}

#[test]
fn status_reports_whether_a_thread_has_a_baseline() {
    let host = FakeHost::default();
    let status = |host: &FakeHost| -> StatusRes {
        let input = encode(&StatusReq {
            session_id: SESSION.to_owned(),
        })
        .unwrap();
        decode(
            block_on(api::dispatch(
                host,
                Some("dyna.owner"),
                SERVICE,
                "status",
                input,
            ))
            .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        status(&host),
        StatusRes {
            tracked: false,
            baseline_bytes: 0
        }
    );
    host.set_sections(&[("dyna.context", "abc")]);
    emit_prompt(&host);
    assert_eq!(
        status(&host),
        StatusRes {
            tracked: true,
            baseline_bytes: 3
        }
    );
}
