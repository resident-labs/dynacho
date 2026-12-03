use crate::diff::REPLACEMENT_HEADER;

use super::{FakeHost, HEADER, SESSION, appended, emit_prompt, pre_model, pre_model_at};

#[test]
fn a_thread_without_a_baseline_gets_the_whole_prompt_once_under_the_replacement_header() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main\nfiles: a\nfiles: b\nfiles: c")]);

    let first = appended(&pre_model_at(&host, 1, 0));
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
    assert!(appended(&pre_model_at(&host, 2, 0)).is_empty());

    host.set_sections(&[("dyna.context", "branch: dev\nfiles: a\nfiles: b\nfiles: c")]);
    let messages = appended(&pre_model_at(&host, 3, 0));
    assert_eq!(
        messages[0].content,
        format!("{HEADER}\n@@ -1,1 +1,1 @@\n-branch: main\n+branch: dev")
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
    let messages = appended(&pre_model_at(&host, 7, 0));
    assert_eq!(
        messages[0].content,
        format!("{HEADER}\n@@ -1,1 +1,1 @@\n-role: root\n+role: lead")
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
    assert_eq!(
        messages[0].content,
        format!("{HEADER}\n@@ -1,1 +0,0 @@\n-You are Nacho.")
    );
    assert_eq!(host.baseline(SESSION).unwrap().0, "");
}

#[test]
fn a_retried_step_gets_the_same_update_and_the_next_step_nothing() {
    let host = FakeHost::default();
    host.set_sections(&[("dyna.context", "branch: main\nfiles: a\nfiles: b\nfiles: c")]);
    emit_prompt(&host);
    host.set_sections(&[("dyna.context", "branch: dev\nfiles: a\nfiles: b\nfiles: c")]);

    let first = appended(&pre_model_at(&host, 3, 0));
    let retry = appended(&pre_model_at(&host, 3, 0));
    assert_eq!(first.len(), 1);
    assert_eq!(retry[0].content, first[0].content);
    assert_eq!(
        first[0].content,
        format!("{HEADER}\n@@ -1,1 +1,1 @@\n-branch: main\n+branch: dev")
    );
    assert!(appended(&pre_model_at(&host, 3, 1)).is_empty());
    assert!(appended(&pre_model_at(&host, 4, 0)).is_empty());
}
