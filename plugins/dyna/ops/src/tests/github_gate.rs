use std::sync::{Arc, Mutex};

use nacho_contracts::tools::PreInvokePayload;

use super::*;
use crate::github_gate::{GateOutcome, on_pre_invoke};
use crate::store::{NS_GITHUB_OP_PAYLOADS, github_op_payload_key};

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

fn payload_exists(host: &FakeHost, op_id: &str) -> bool {
    host.kv
        .lock()
        .unwrap()
        .contains_key(&(NS_GITHUB_OP_PAYLOADS.to_owned(), github_op_payload_key(op_id)))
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
fn create_repo_is_global_op_and_repo_grants_are_repo_scoped() {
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
    assert!(!got.operation.args.to_string().contains(&huge_body));
    assert_eq!(got.operation.args["repo"], "acme/app");
    assert_eq!(got.operation.args["branch"], "feat");
    assert_eq!(got.operation.args["file_count"], 2);
    assert_eq!(got.operation.args["deleted_count"], 1);
    assert!(payload_exists(&host, &op_id));

    let decided = decide_allow_root(&host, &op_id);
    assert_eq!(decided.operation.state, OpState::Done);
    assert!(!payload_exists(&host, &op_id));
    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, services::GITHUB);
    assert_eq!(recorded[0].1["arguments"], input.arguments);
}

#[test]
fn failed_tool_result_and_removed_repo_settle_failed_and_clean_payload() {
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
    let failed = decide_allow_root(&host, &fail_id);
    assert_eq!(failed.operation.state, OpState::Failed);
    assert!(!payload_exists(&host, &fail_id));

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
    host.set_room_repos("r1", &[]);
    let removed_res = decide_allow_root(&host, &removed_id);
    assert_eq!(removed_res.operation.state, OpState::Failed);
    assert_eq!(removed_res.operation.result.unwrap().cause, "repo_not_in_room");
    assert!(!payload_exists(&host, &removed_id));
}

#[test]
fn denied_and_expired_ops_clean_stored_payload() {
    let host = FakeHost::default();
    host.set_room_repos("r1", &["acme/app"]);
    let deny_req = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_issue".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "title": "nope"}),
        result: None,
    };
    let deny_id = assert_halt_json(&deny_req, invoke_gate(&host, deny_req.clone()), "pending")
        ["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(payload_exists(&host, &deny_id));
    let _: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({"id": &deny_id, "decision": "deny", "actor_session": "root"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(!payload_exists(&host, &deny_id));

    let exp_req = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_issue".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "title": "expire-me"}),
        result: None,
    };
    let exp_id = assert_halt_json(&exp_req, invoke_gate(&host, exp_req.clone()), "pending")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(payload_exists(&host, &exp_id));
    host.set_now(1_000_000 + crate::models::DEFAULT_EXPIRES_IN_MS + 1);
    let _: OpExpireRes = decode(call(&host, "op_expire", json!({})).unwrap()).unwrap();
    assert!(!payload_exists(&host, &exp_id));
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
