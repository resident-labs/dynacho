use nacho_contracts::agent::PreModelMessage;
use serde_json::{Value, json};

use crate::api;
use crate::diff::REPLACEMENT_HEADER;
use crate::host::{block_on, decode};
use crate::link;
use crate::manifest::{ID, LINK_SERVICE, SERVICE};
use crate::models::BridgePreModelRes;
use crate::tests::{FakeHost, HEADER, SESSION, appended, emit_prompt, pre_model_at};

fn link_pre_model(host: &FakeHost, turn_id: u64, step: u32) -> Vec<PreModelMessage> {
    let envelope = json!({
        "session_id": SESSION,
        "room_id": "room_1",
        "payload": {
            "session_id": "box-local",
            "turn_id": turn_id,
            "step": step,
            "messages": []
        }
    });
    let out = block_on(api::dispatch(host, SERVICE, "link_pre_model", envelope)).unwrap();
    let res: BridgePreModelRes = decode(out).unwrap();
    res.append
}

fn contents(messages: &[PreModelMessage]) -> Vec<String> {
    messages.iter().map(|m| m.content.clone()).collect()
}

#[test]
fn a_box_session_gets_the_diff_in_append_under_the_host_session() {
    let host = FakeHost::default();
    host.set_sections(&[
        ("dyna.context", "branch: main"),
        ("dyna.agents-md", "rules v1"),
    ]);
    emit_prompt(&host);
    host.set_sections(&[
        ("dyna.context", "branch: main"),
        ("dyna.agents-md", "rules v2"),
    ]);

    let append = link_pre_model(&host, 3, 1);
    assert_eq!(
        contents(&append),
        [format!("{HEADER}\n- rules v1\n+ rules v2")]
    );
    assert!(!append[0].visible);
    assert!(append[0].images.is_empty());
    assert!(host.baseline("box-local").is_none());
    assert_eq!(host.baseline(SESSION).unwrap().0, "branch: main\nrules v2");
}

#[test]
fn a_retried_step_gets_the_same_append_on_both_paths_and_the_next_step_nothing() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev")]);

    let first = contents(&link_pre_model(&host, 3, 1));
    let retry = contents(&link_pre_model(&host, 3, 1));
    assert_eq!(first, retry);
    assert_eq!(first, [format!("{HEADER}\n- branch: main\n+ branch: dev")]);
    let by_loop = contents(&appended(&pre_model_at(&host, 3, 1)));
    assert_eq!(by_loop, first);
    assert!(link_pre_model(&host, 3, 2).is_empty());
    assert!(appended(&pre_model_at(&host, 3, 3)).is_empty());
}

#[test]
fn a_base_change_reaches_a_host_session_and_a_box_session() {
    let host = FakeHost::default();
    host.set_base("role: root");
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    assert_eq!(
        host.baseline(SESSION).unwrap().0,
        "role: root\n\nbranch: main"
    );

    host.set_base("role: lead");
    let by_loop = contents(&appended(&pre_model_at(&host, 7, 1)));
    assert_eq!(by_loop, [format!("{HEADER}\n- role: root\n+ role: lead")]);

    host.set_base("role: worker");
    let by_link = contents(&link_pre_model(&host, 8, 1));
    assert_eq!(by_link, [format!("{HEADER}\n- role: lead\n+ role: worker")]);
}

#[test]
fn a_session_without_a_baseline_gets_the_whole_prompt_once_under_the_replacement_header() {
    let host = FakeHost::default();
    host.set_base("You are a Dyna agent.");
    host.set_sections(&[
        ("dyna.context", "branch: main"),
        ("dyna.agents-md", "rules"),
    ]);

    let first = link_pre_model(&host, 1, 1);
    assert_eq!(first.len(), 1);
    assert!(!first[0].visible);
    assert_eq!(
        first[0].content,
        format!("{REPLACEMENT_HEADER}\nYou are a Dyna agent.\n\nbranch: main\nrules")
    );
    assert_eq!(
        host.baseline(SESSION).unwrap().0,
        "You are a Dyna agent.\n\nbranch: main\nrules"
    );
    assert!(link_pre_model(&host, 1, 2).is_empty());
}

#[test]
fn an_empty_prompt_for_a_session_without_a_baseline_appends_nothing() {
    let host = FakeHost::default();
    assert!(link_pre_model(&host, 1, 1).is_empty());
    assert_eq!(host.baseline(SESSION).unwrap().0, "");
}

#[test]
fn when_context_cannot_resolve_the_session_the_probe_drops_the_turn_one_base() {
    let host = FakeHost::default();
    host.set_base("You are Nacho.");
    emit_prompt(&host);
    host.set_base("");

    let append = contents(&link_pre_model(&host, 2, 1));
    assert_eq!(append, [format!("{HEADER}\n- You are Nacho.")]);
    assert_eq!(host.baseline(SESSION).unwrap().0, "");
}

#[test]
fn the_allowlist_registration_asks_dyna_link_for_link_pre_model() {
    let host = FakeHost::default();
    block_on(link::register_allowlist(&host)).unwrap();
    let allows: Vec<Value> = host.calls_to(LINK_SERVICE, "allow");
    assert_eq!(
        allows,
        [json!({
            "plugin_id": ID,
            "service": SERVICE,
            "methods": ["link_pre_model"]
        })]
    );
}
