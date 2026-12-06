use std::sync::{Arc, Mutex};

use nacho_contracts::tools::PreInvokePayload;

use super::*;
use crate::github_gate::{GateOutcome, encode_repo_kind_segment, on_pre_invoke};
use crate::store::github_op_payload_key;

fn invoke_gate(host: &FakeHost, payload: PreInvokePayload) -> GateOutcome {
    block_on(on_pre_invoke(host, &Gate::default(), payload))
}

fn assert_pass_unchanged(input: &PreInvokePayload, outcome: GateOutcome) {
    let GateOutcome::Pass(passed) = outcome else {
        panic!("expected Pass for {}", input.tool_name);
    };
    assert_eq!(passed.session_id, input.session_id);
    assert_eq!(passed.tool_name, input.tool_name);
    assert_eq!(passed.arguments, input.arguments);
    assert!(passed.result.is_none());
}

fn assert_halt_json(input: &PreInvokePayload, outcome: GateOutcome, expected_state: &str) -> Value {
    let GateOutcome::Halt(halted) = outcome else {
        panic!("expected Halt for {}", input.tool_name);
    };
    assert_eq!(halted.session_id, input.session_id);
    assert_eq!(halted.tool_name, input.tool_name);
    assert_eq!(halted.arguments, input.arguments);
    let result = halted.result.expect("halted payload must include result");
    assert!(!result.ok);
    let body: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(body["state"], expected_state, "{body}");
    body
}

fn grant_kinds(host: &FakeHost, to: &str, kinds: &[&str]) {
    call(
        host,
        "link_op",
        json!({
            "session_id": "root",
            "room_id": "r1",
            "payload": { "action": "grant", "session": to, "kinds": kinds }
        }),
    )
    .unwrap();
}

fn payload_id_for(host: &FakeHost, op_id: &str) -> String {
    let got: OpGetRes = decode(call(host, "op_get", json!({"id": op_id})).unwrap()).unwrap();
    got.operation.args["payload_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn payload_exists(host: &FakeHost, payload_id: &str) -> bool {
    host.kv.lock().unwrap().contains_key(&(
        NS_GITHUB_OP_PAYLOADS.to_owned(),
        github_op_payload_key(payload_id),
    ))
}

fn decide_allow_root(host: &FakeHost, op_id: &str) -> OpDecideRes {
    decode(
        call(
            host,
            "op_decide",
            json!({"id": op_id, "decision": "allow", "actor_session": "root"}),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn room_membership_gates_reads_and_writes_for_root_and_children() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["Acme/Repo-A"]);
    host.set_room_repos("r2", &["acme/private-b"]);

    for tool in [
        "github_get_file",
        "github_list_prs",
        "github_read_pr",
        "github_list_issues",
        "github_read_issue",
    ] {
        let in_room = PreInvokePayload {
            session_id: "worker".to_owned(),
            tool_name: tool.to_owned(),
            arguments: json!({"owner": "acme", "repo": "repo-a", "number": 1}),
            result: None,
        };
        assert_pass_unchanged(&in_room, invoke_gate(&host, in_room.clone()));

        for caller in ["root", "worker"] {
            let out_room = PreInvokePayload {
                session_id: caller.to_owned(),
                tool_name: tool.to_owned(),
                arguments: json!({"owner": "acme", "repo": "private-b", "number": 1}),
                result: None,
            };
            let denied = assert_halt_json(&out_room, invoke_gate(&host, out_room.clone()), "denied");
            assert!(denied["error"].as_str().unwrap().contains("not registered"));
        }
    }

    let root_out_write = PreInvokePayload {
        session_id: "root".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "private-b", "title": "x", "head": "h"}),
        result: None,
    };
    assert_halt_json(&root_out_write, invoke_gate(&host, root_out_write.clone()), "denied");

    let whoami = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_whoami".to_owned(),
        arguments: json!({}),
        result: None,
    };
    assert_pass_unchanged(&whoami, invoke_gate(&host, whoami.clone()));
}

#[test]
fn dot_prefixed_repo_passes_in_room_read_and_repo_scoped_grant() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["org/.github"]);

    let read = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_get_file".to_owned(),
        arguments: json!({"owner": "org", "repo": ".github", "path": "profile/README.md"}),
        result: None,
    };
    assert_pass_unchanged(&read, invoke_gate(&host, read.clone()));

    let write = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "org", "repo": ".github", "title": "docs", "head": "feat"}),
        result: None,
    };
    let receipt = assert_halt_json(&write, invoke_gate(&host, write.clone()), "pending");
    let op_id = receipt["id"].as_str().unwrap();
    let got: OpGetRes = decode(call(&host, "op_get", json!({"id": op_id})).unwrap()).unwrap();
    let expected_kind = format!(
        "github.github_create_pr.{}",
        encode_repo_kind_segment("org/.github")
    );
    assert_eq!(got.operation.kind, expected_kind);

    grant_kinds(&host, "worker", &[&expected_kind]);
    assert_pass_unchanged(&write, invoke_gate(&host, write.clone()));
}

#[test]
fn root_passes_in_room_writes_and_global_create_repo() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/app"]);
    let cases = [
        ("github_create_repo", json!({"name": "new-repo"})),
        ("github_create_branch", json!({"owner": "acme", "repo": "app", "branch": "feat"})),
        ("github_put_file", json!({"owner": "acme", "repo": "app", "path": "a.txt", "content": "x", "message": "m"})),
        ("github_commit_files", json!({"owner": "acme", "repo": "app", "branch": "b", "parent_sha": "s", "message": "m"})),
        ("github_create_pr", json!({"owner": "acme", "repo": "app", "title": "t", "head": "h"})),
        ("github_merge_pr", json!({"owner": "acme", "repo": "app", "number": 7})),
        ("github_create_issue", json!({"owner": "acme", "repo": "app", "title": "bug"})),
        ("github_comment_issue", json!({"owner": "acme", "repo": "app", "number": 3, "body": "hi"})),
    ];
    for (tool_name, arguments) in cases {
        let input = PreInvokePayload {
            session_id: "root".to_owned(),
            tool_name: tool_name.to_owned(),
            arguments,
            result: None,
        };
        assert_pass_unchanged(&input, invoke_gate(&host, input.clone()));
    }
    let list: OpListRes = decode(call(&host, "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert!(list.operations.is_empty());
}

#[test]
fn create_repo_is_global_op_with_name_in_summary_and_repo_grants_are_scoped() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/repo-a", "acme/repo-b"]);
    grant_kinds(&host, "worker", &["github.github_create_pr.acme/repo-a"]);

    let create_pending = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_repo".to_owned(),
        arguments: json!({"name": "brand-new"}),
        result: None,
    };
    let receipt = assert_halt_json(
        &create_pending,
        invoke_gate(&host, create_pending.clone()),
        "pending",
    );
    let create_op_id = receipt["id"].as_str().unwrap();
    let got: OpGetRes = decode(call(&host, "op_get", json!({"id": create_op_id})).unwrap()).unwrap();
    assert_eq!(got.operation.kind, "github.github_create_repo");
    assert!(got.operation.summary.contains("brand-new"));

    grant_kinds(&host, "worker", &["github.github_create_repo"]);
    assert_pass_unchanged(&create_pending, invoke_gate(&host, create_pending.clone()));

    let repo_a = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "repo-a", "title": "A", "head": "feat-a"}),
        result: None,
    };
    assert_pass_unchanged(&repo_a, invoke_gate(&host, repo_a.clone()));

    let repo_b = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "repo-b", "title": "B", "head": "feat-b"}),
        result: None,
    };
    assert_halt_json(&repo_b, invoke_gate(&host, repo_b.clone()), "pending");
}

#[test]
fn pending_op_keeps_large_body_out_of_op_args_and_executes_cleanly() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/app"]);
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen_exec = Arc::clone(&seen);
    host.set_executor(Box::new(move |svc, payload| {
        seen_exec.lock().unwrap().push((svc.to_owned(), payload));
        Ok(json!({
            "ok": true, "summary": "Committed 2 file(s)", "output": "ok",
            "file_path": null, "additions": 0, "deletions": 0
        }))
    }));

    let huge_body = "x".repeat(4096);
    let input = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_commit_files".to_owned(),
        arguments: json!({
            "owner": "acme", "repo": "app", "branch": "feat", "parent_sha": "abc", "message": "push",
            "files": [{"path": "a.rs", "content": huge_body}, {"path": "b.rs", "content": "small"}],
            "deleted_paths": ["old.rs"]
        }),
        result: None,
    };
    let receipt = assert_halt_json(&input, invoke_gate(&host, input.clone()), "pending");
    let op_id = receipt["id"].as_str().unwrap().to_owned();
    let got: OpGetRes = decode(call(&host, "op_get", json!({"id": &op_id})).unwrap()).unwrap();
    let pid = got.operation.args["payload_id"].as_str().unwrap().to_owned();
    assert!(!got.operation.args.to_string().contains(&huge_body));
    assert_eq!(got.operation.args["repo"], "acme/app");
    assert_eq!(got.operation.args["branch"], "feat");
    assert_eq!(got.operation.args["file_count"], 2);
    assert_eq!(got.operation.args["deleted_count"], 1);
    assert!(got.operation.summary.contains("acme/app") && got.operation.summary.contains("feat"));
    assert!(payload_exists(&host, &pid));

    let decided = decide_allow_root(&host, &op_id);
    assert_eq!(decided.operation.state, OpState::Done);
    assert!(!payload_exists(&host, &pid));
    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, services::GITHUB);
    assert_eq!(recorded[0].1["arguments"], input.arguments);
}

#[test]
fn payload_write_failure_leaves_no_pending_op() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/app"]);
    host.fail_payload_write.store(true, Ordering::SeqCst);

    let input = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "title": "fail", "head": "h"}),
        result: None,
    };
    let denied = assert_halt_json(&input, invoke_gate(&host, input.clone()), "denied");
    assert!(denied["error"].as_str().unwrap().contains("stage github payload"));
    let list: OpListRes = decode(call(&host, "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert!(list.operations.is_empty());
}

#[test]
fn tampered_payload_digest_and_closed_caller_fail_deferred_execution() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/app"]);
    let called = Arc::new(AtomicBool::new(false));
    let called_exec = Arc::clone(&called);
    host.set_executor(Box::new(move |_, _| {
        called_exec.store(true, Ordering::SeqCst);
        Ok(json!({"ok": true, "summary": "ok", "output": "ok"}))
    }));

    let req1 = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "title": "orig", "head": "h"}),
        result: None,
    };
    let op1 = assert_halt_json(&req1, invoke_gate(&host, req1.clone()), "pending")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pid1 = payload_id_for(&host, &op1);
    let key1 = (NS_GITHUB_OP_PAYLOADS.to_owned(), github_op_payload_key(&pid1));
    if let Some(entry) = host.kv.lock().unwrap().get_mut(&key1) {
        entry["arguments"]["title"] = json!("tampered");
    }
    let tampered = decide_allow_root(&host, &op1);
    assert_eq!(tampered.operation.state, OpState::Failed);
    assert_eq!(tampered.operation.result.unwrap().cause, "payload_mismatch");
    assert!(!called.load(Ordering::SeqCst));

    let req2 = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_issue".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "title": "closed-caller"}),
        result: None,
    };
    let op2 = assert_halt_json(&req2, invoke_gate(&host, req2.clone()), "pending")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    *host.sessions.lock().unwrap() = vec![
        json!({"session": {"id": "root", "parent": null, "state": "open"}}),
        json!({"session": {"id": "lead", "parent": "root", "state": "open"}}),
        json!({"session": {"id": "worker", "parent": "lead", "state": "closed"}}),
    ];
    let closed_res = decide_allow_root(&host, &op2);
    assert_eq!(closed_res.operation.state, OpState::Failed);
    assert_eq!(closed_res.operation.result.unwrap().cause, "session_closed");
    assert!(!called.load(Ordering::SeqCst));
}

#[test]
fn failed_tool_result_removed_repo_and_expiry_reclaim_payloads() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/app"]);
    host.set_executor(Box::new(|_, _| {
        Ok(json!({
            "ok": false, "summary": "merge conflict", "output": "cannot merge",
            "file_path": null, "additions": 0, "deletions": 0
        }))
    }));

    let fail_req = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_merge_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "number": 4}),
        result: None,
    };
    let fail_id = assert_halt_json(&fail_req, invoke_gate(&host, fail_req.clone()), "pending")
        ["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let fail_pid = payload_id_for(&host, &fail_id);
    let failed = decide_allow_root(&host, &fail_id);
    assert_eq!(failed.operation.state, OpState::Failed);
    assert!(!payload_exists(&host, &fail_pid));

    let removed_req = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "title": "removed", "head": "h"}),
        result: None,
    };
    let removed_id =
        assert_halt_json(&removed_req, invoke_gate(&host, removed_req.clone()), "pending")["id"]
            .as_str()
            .unwrap()
            .to_owned();
    let removed_pid = payload_id_for(&host, &removed_id);
    host.set_room_repos("r1", &[]);
    let removed_res = decide_allow_root(&host, &removed_id);
    assert_eq!(removed_res.operation.state, OpState::Failed);
    assert_eq!(removed_res.operation.result.unwrap().cause, "repo_not_in_room");
    assert!(!payload_exists(&host, &removed_pid));

    host.kv.lock().unwrap().insert(
        (
            NS_GITHUB_OP_PAYLOADS.to_owned(),
            github_op_payload_key("orphan-expired"),
        ),
        json!({"expires_at_ms": 1_000_500}),
    );
    host.set_now(1_000_600);
    let _: OpExpireRes = decode(call(&host, "op_expire", json!({})).unwrap()).unwrap();
    assert!(!payload_exists(&host, "orphan-expired"));
}

#[test]
fn malformed_segments_unknown_tool_and_unknown_session_fail_closed_denied() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/app"]);
    for bad in [
        json!({"owner": "", "repo": "app"}),
        json!({"owner": "acme/evil", "repo": "app"}),
        json!({"owner": "..", "repo": "app"}),
        json!({"owner": "acme", "repo": "a b"}),
        json!({"owner": "acme", "repo": "*"}),
    ] {
        let req = PreInvokePayload {
            session_id: "root".to_owned(),
            tool_name: "github_get_file".to_owned(),
            arguments: bad,
            result: None,
        };
        assert_halt_json(&req, invoke_gate(&host, req.clone()), "denied");
    }

    let unknown_tool = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_delete_repo".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app"}),
        result: None,
    };
    assert_halt_json(&unknown_tool, invoke_gate(&host, unknown_tool.clone()), "denied");

    let unknown_session = PreInvokePayload {
        session_id: "ghost".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app"}),
        result: None,
    };
    assert_halt_json(&unknown_session, invoke_gate(&host, unknown_session.clone()), "denied");
    let list: OpListRes = decode(call(&host, "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert!(list.operations.is_empty());
}
