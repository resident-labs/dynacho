use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nacho_contracts::agent::{
    PreModelMessage, PreModelPayload, SystemPromptPayload, SystemPromptSection,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::Value;

use crate::diff::REPLACEMENT_HEADER;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, TOPIC_SYSTEM_PROMPT};
use crate::models::{StatusReq, StatusRes};
use crate::{api, handler, store};

const SESSION: &str = "ses_a";
const HEADER: &str = "[System context updated]";

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    base: Mutex<String>,
    sections: Mutex<Vec<SystemPromptSection>>,
    emits: AtomicUsize,
    probes: AtomicUsize,
    reject_writes: AtomicBool,
}

impl FakeHost {
    fn set_base(&self, base: &str) {
        *self.base.lock().unwrap() = base.to_owned();
    }

    fn set_sections(&self, sections: &[(&str, &str)]) {
        *self.sections.lock().unwrap() = sections
            .iter()
            .map(|(id, content)| SystemPromptSection {
                id: (*id).to_owned(),
                priority: 0,
                content: (*content).to_owned(),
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
            (services::STORAGE, "kv_put") => self.kv_put(input),
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let value = self
            .kv
            .lock()
            .unwrap()
            .get(&(req.namespace, req.key))
            .map(|(v, _)| v.clone());
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        if self.reject_writes.load(Ordering::SeqCst) {
            return Err(HostError::new("storage_failed", "write rejected"));
        }
        let mut guard = self.kv.lock().unwrap();
        let key = (req.namespace, req.key);
        let writes = guard.get(&key).map_or(0, |(_, writes)| *writes);
        guard.insert(key, (req.value, writes + 1));
        Ok(Value::Null)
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
            if payload.sections.iter().any(|s| s.id == ID) {
                self.probes.fetch_add(1, Ordering::SeqCst);
            } else {
                self.emits.fetch_add(1, Ordering::SeqCst);
            }
            let contributed = self.sections.lock().unwrap().clone();
            payload.sections.extend(contributed);
            payload.base = self.base.lock().unwrap().clone();
            handler::on_system_prompt(self, encode(&payload)?).await
        })
    }
}

fn emit_prompt(host: &FakeHost) {
    let request = SystemPromptPayload {
        session_id: SESSION.to_owned(),
        base: String::new(),
        sections: Vec::new(),
    };
    block_on(host.emit_intercept(TOPIC_SYSTEM_PROMPT, encode(&request).unwrap())).unwrap();
}

fn pre_model(host: &FakeHost) -> PreModelPayload {
    pre_model_at(host, 7, 2)
}

fn pre_model_at(host: &FakeHost, turn_id: u64, step: u32) -> PreModelPayload {
    let input = PreModelPayload {
        session_id: SESSION.to_owned(),
        turn_id,
        step,
        messages: Vec::new(),
    };
    run_pre_model(host, input)
}

fn run_pre_model(host: &FakeHost, input: PreModelPayload) -> PreModelPayload {
    let output = block_on(handler::on_pre_model(host, encode(&input).unwrap())).unwrap();
    decode(output).unwrap()
}

fn appended(output: &PreModelPayload) -> Vec<PreModelMessage> {
    output.messages.clone()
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

    let output = pre_model(&host);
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

    let output = pre_model(&host);
    let messages = appended(&output);
    assert_eq!(messages.len(), 1);
    assert!(!messages[0].visible);
    assert_eq!(
        messages[0].content,
        format!("{HEADER}\n- branch: main\n+ branch: dev")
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

    let messages = appended(&pre_model(&host));
    assert_eq!(messages[0].content, format!("{HEADER}\nx"));
}

#[test]
fn removing_every_section_still_reports_what_was_removed() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[]);

    let messages = appended(&pre_model(&host));
    assert_eq!(messages[0].content, format!("{HEADER}\n- branch: main"));
    assert_eq!(host.baseline(SESSION).unwrap().0, "");
}

#[test]
fn sequential_diffs_run_against_the_last_stored_baseline() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "a\nkeep1\nkeep2\nkeep3")]);
    emit_prompt(&host);

    host.set_sections(&[("dyna.context", "b\nkeep1\nkeep2\nkeep3")]);
    let first = appended(&pre_model_at(&host, 7, 1));
    assert_eq!(first[0].content, format!("{HEADER}\n- a\n+ b"));

    host.set_sections(&[("dyna.context", "c\nkeep1\nkeep2\nkeep3")]);
    let second = appended(&pre_model_at(&host, 7, 2));
    assert_eq!(second[0].content, format!("{HEADER}\n- b\n+ c"));

    assert!(appended(&pre_model_at(&host, 7, 3)).is_empty());
}

#[test]
fn a_thread_without_a_baseline_gets_the_whole_prompt_once_under_the_replacement_header() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main\nfiles: a\nfiles: b\nfiles: c")]);

    let first = appended(&pre_model_at(&host, 1, 1));
    assert_eq!(first.len(), 1);
    assert!(!first[0].visible);
    assert_eq!(
        first[0].content,
        format!("{REPLACEMENT_HEADER}\nbranch: main\nfiles: a\nfiles: b\nfiles: c")
    );
    assert_eq!(
        host.baseline(SESSION).unwrap().0,
        "branch: main\nfiles: a\nfiles: b\nfiles: c"
    );
    assert!(appended(&pre_model_at(&host, 1, 2)).is_empty());

    host.set_sections(&[("dyna.context", "branch: dev\nfiles: a\nfiles: b\nfiles: c")]);
    let messages = appended(&pre_model_at(&host, 1, 3));
    assert_eq!(
        messages[0].content,
        format!("{HEADER}\n- branch: main\n+ branch: dev")
    );
}

#[test]
fn a_session_without_a_baseline_and_an_empty_prompt_appends_nothing() {
    let host = FakeHost::default();
    assert!(appended(&pre_model(&host)).is_empty());
    assert_eq!(host.baseline(SESSION).unwrap().0, "");
}

#[test]
fn a_base_change_is_diffed_like_a_section_change() {
    let host = FakeHost::default();
    host.set_base("role: root");
    host.set_sections(&[("dyna.context", "branch: main\nfiles: a\nfiles: b")]);
    emit_prompt(&host);
    assert_eq!(
        host.baseline(SESSION).unwrap().0,
        "role: root\n\nbranch: main\nfiles: a\nfiles: b"
    );

    host.set_base("role: lead");
    let messages = appended(&pre_model_at(&host, 7, 1));
    assert_eq!(
        messages[0].content,
        format!("{HEADER}\n- role: root\n+ role: lead")
    );
    assert_eq!(
        host.baseline(SESSION).unwrap().0,
        "role: lead\n\nbranch: main\nfiles: a\nfiles: b"
    );
}

#[test]
fn a_base_context_cannot_resolve_is_dropped_with_its_lines_in_the_diff() {
    let host = FakeHost::default();
    host.set_base("You are Nacho.");
    emit_prompt(&host);
    host.set_base("");

    let messages = appended(&pre_model(&host));
    assert_eq!(messages[0].content, format!("{HEADER}\n- You are Nacho."));
    assert_eq!(host.baseline(SESSION).unwrap().0, "");
}

#[test]
fn a_retried_step_gets_the_same_update_and_the_next_step_nothing() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main\nfiles: a\nfiles: b\nfiles: c")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev\nfiles: a\nfiles: b\nfiles: c")]);

    let first = appended(&pre_model_at(&host, 3, 1));
    let retry = appended(&pre_model_at(&host, 3, 1));
    assert_eq!(first.len(), 1);
    assert_eq!(retry[0].content, first[0].content);
    assert_eq!(
        first[0].content,
        format!("{HEADER}\n- branch: main\n+ branch: dev")
    );
    assert!(appended(&pre_model_at(&host, 3, 2)).is_empty());
    assert!(appended(&pre_model_at(&host, 3, 3)).is_empty());
}

#[test]
fn the_probe_emission_does_not_overwrite_the_baseline() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    let before = host.baseline(SESSION).unwrap();

    let probe = SystemPromptPayload {
        session_id: SESSION.to_owned(),
        base: String::new(),
        sections: vec![
            SystemPromptSection {
                id: ID.to_owned(),
                priority: 0,
                content: String::new(),
            },
            SystemPromptSection {
                id: "dyna.context".to_owned(),
                priority: 0,
                content: "something else".to_owned(),
            },
        ],
    };
    let out: SystemPromptPayload =
        decode(block_on(handler::on_system_prompt(&host, encode(&probe).unwrap())).unwrap())
            .unwrap();
    assert_eq!(out.sections.len(), 2);
    assert_eq!(host.baseline(SESSION).unwrap(), before);

    host.set_sections(&[("dyna.context", "branch: dev")]);
    pre_model(&host);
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

    assert!(appended(&pre_model(&host)).is_empty());
}

#[test]
fn the_payload_keeps_other_fields_and_earlier_messages() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev")]);

    let input = PreModelPayload {
        session_id: SESSION.to_owned(),
        turn_id: 7,
        step: 2,
        messages: vec![PreModelMessage {
            content: "earlier".to_owned(),
            images: Vec::new(),
            visible: true,
        }],
    };
    let output = run_pre_model(&host, input);
    assert_eq!(output.turn_id, 7);
    assert_eq!(output.step, 2);
    let messages = appended(&output);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].content, "earlier");
    assert!(!messages[1].visible);
}

#[test]
fn a_rejected_write_appends_nothing_and_keeps_the_baseline() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev")]);
    host.reject_writes.store(true, Ordering::SeqCst);

    assert!(appended(&pre_model(&host)).is_empty());
    assert_eq!(host.baseline(SESSION).unwrap().0, "branch: main");

    host.reject_writes.store(false, Ordering::SeqCst);
    assert_eq!(appended(&pre_model(&host)).len(), 1);
}

#[test]
fn status_reports_whether_a_thread_has_a_baseline() {
    let host = FakeHost::default();
    let status = |host: &FakeHost| -> StatusRes {
        let input = encode(&StatusReq {
            session_id: SESSION.to_owned(),
        })
        .unwrap();
        decode(block_on(api::dispatch(host, SERVICE, "status", input)).unwrap()).unwrap()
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
