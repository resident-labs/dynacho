use nacho_contracts::projects::ProjectInfo;
use serde_json::{Value, json};

use super::{FakeHost, bind_local_project, call, turn_input};

fn warnings(host: &FakeHost) -> Vec<String> {
    host.logs
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.starts_with("warn:"))
        .cloned()
        .collect()
}

fn stored(host: &FakeHost, key: &str) -> Option<Value> {
    host.store
        .lock()
        .unwrap()
        .get(&("runtime_podman".to_owned(), key.to_owned()))
        .cloned()
}

#[test]
fn a_failed_workspace_mkdir_logs_and_leaves_the_workspace_unbound() {
    let host = FakeHost::default();
    *host.fail_mkdir.lock().unwrap() = true;
    call(&host, "run_turn", turn_input("s-mkdir", None)).expect("wake still succeeds");
    let warned = warnings(&host);
    assert!(
        warned
            .iter()
            .any(|w| w.contains("binding the workspace of s-mkdir failed")
                && w.contains("workspace_mkdir_failed"))
    );
    let record = stored(&host, "box:s-mkdir").expect("box record");
    assert_eq!(record["workspace_bound"], json!(false));
    let urls: Vec<String> = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.url.clone())
        .collect();
    assert!(
        !urls
            .iter()
            .any(|u| u.ends_with("/service/service.projects/add"))
    );
}

#[test]
fn a_failed_file_push_logs_the_file_and_is_retried_next_turn() {
    let host = FakeHost::default();
    bind_local_project(&host);
    *host.git_ls_files.lock().unwrap() = "a.txt\nb.txt\n".to_owned();
    {
        let mut local = host.local_files.lock().unwrap();
        local.insert("a.txt".to_owned(), "a".to_owned());
        local.insert("b.txt".to_owned(), "b".to_owned());
    }
    *host.fail_remote_write.lock().unwrap() = Some("b.txt".to_owned());
    call(&host, "run_turn", turn_input("s-push", None)).expect("first turn");
    assert!(
        warnings(&host)
            .iter()
            .any(|w| w.contains("failed for 1 file(s)") && w.contains("b.txt"))
    );
    assert!(stored(&host, "sync_fp:s-push").is_none());
    assert!(!host.remote_files.lock().unwrap().contains_key("b.txt"));

    *host.fail_remote_write.lock().unwrap() = None;
    call(&host, "run_turn", turn_input("s-push", None)).expect("second turn");
    assert!(host.remote_files.lock().unwrap().contains_key("b.txt"));
    assert!(stored(&host, "sync_fp:s-push").is_some());
}

#[test]
fn an_oversized_file_is_skipped_with_a_warning_and_the_push_still_counts() {
    let host = FakeHost::default();
    bind_local_project(&host);
    *host.git_ls_files.lock().unwrap() = "big.bin\nsmall.txt\n".to_owned();
    {
        let mut local = host.local_files.lock().unwrap();
        local.insert("big.bin".to_owned(), "x".repeat(256 * 1024 + 1));
        local.insert("small.txt".to_owned(), "ok".to_owned());
    }
    call(&host, "run_turn", turn_input("s-big", None)).expect("turn");
    assert!(
        warnings(&host)
            .iter()
            .any(|w| w.contains("left out 1 file(s) over the size limits") && w.contains("big.bin"))
    );
    let remote = host.remote_files.lock().unwrap();
    assert!(remote.contains_key("small.txt"));
    assert!(!remote.contains_key("big.bin"));
    drop(remote);
    assert!(stored(&host, "sync_fp:s-big").is_some());
}

#[test]
fn a_session_without_a_bound_project_pushes_nothing_even_when_a_default_exists() {
    let host = FakeHost::default();
    *host.default_project.lock().unwrap() = Some(ProjectInfo {
        id: "proj-default".to_owned(),
        name: "default".to_owned(),
        root_path: "/tmp".to_owned(),
        git_branch: None,
        changed_count: 0,
    });
    host.local_files
        .lock()
        .unwrap()
        .insert("secret.db".to_owned(), "x".to_owned());
    call(&host, "run_turn", turn_input("s-unbound", None)).expect("turn");
    assert!(host.remote_files.lock().unwrap().is_empty());
}
