use std::sync::atomic::Ordering;

use serde_json::json;

use super::{FakeHost, SESSION, appended, emit_prompt, pre_model_at};

fn signals(host: &FakeHost) -> Vec<serde_json::Value> {
    host.signals.lock().unwrap().clone()
}

#[test]
fn a_fresh_update_signals_once_and_a_same_step_replay_stays_quiet() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev")]);

    assert_eq!(appended(&pre_model_at(&host, 7, 0)).len(), 1);
    assert_eq!(signals(&host), vec![json!({ "session_id": SESSION })]);

    assert_eq!(appended(&pre_model_at(&host, 7, 0)).len(), 1);
    assert_eq!(signals(&host).len(), 1);

    host.set_sections(&[("dyna.context", "branch: next")]);
    assert_eq!(appended(&pre_model_at(&host, 8, 0)).len(), 1);
    assert_eq!(signals(&host).len(), 2);
}

#[test]
fn the_first_whole_prompt_replacement_signals() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);

    assert_eq!(appended(&pre_model_at(&host, 1, 0)).len(), 1);
    assert_eq!(signals(&host).len(), 1);
}

#[test]
fn unchanged_empty_and_later_steps_stay_quiet() {
    let host = FakeHost::default();
    assert!(appended(&pre_model_at(&host, 1, 0)).is_empty());

    host.set_sections(&[("dyna.context", "alpha\nbeta")]);
    emit_prompt(&host);
    assert!(appended(&pre_model_at(&host, 2, 0)).is_empty());
    host.set_sections(&[("dyna.context", "alpha\nbeta\n")]);
    assert!(appended(&pre_model_at(&host, 3, 0)).is_empty());

    host.set_sections(&[("dyna.context", "changed")]);
    assert!(appended(&pre_model_at(&host, 4, 1)).is_empty());
    assert!(signals(&host).is_empty());
}

#[test]
fn a_failed_baseline_write_appends_and_signals_nothing() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev")]);
    host.reject_writes.store(true, Ordering::SeqCst);

    assert!(appended(&pre_model_at(&host, 7, 0)).is_empty());
    assert!(signals(&host).is_empty());

    host.reject_writes.store(false, Ordering::SeqCst);
    assert_eq!(appended(&pre_model_at(&host, 7, 0)).len(), 1);
    assert_eq!(signals(&host).len(), 1);
}
