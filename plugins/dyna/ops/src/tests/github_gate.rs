use std::sync::{Arc, Mutex};

use nacho_contracts::tools::PreInvokePayload;

use super::*;
use crate::github_gate::{GateOutcome, on_pre_invoke};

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

fn assert_halt_unchanged(
    input: &PreInvokePayload,
    outcome: GateOutcome,
) -> nacho_contracts::tools::InvokeToolRes {
    let GateOutcome::Halt(halted) = outcome else {
        panic!("expected Halt for {}", input.tool_name);
    };
    assert_eq!(halted.session_id, input.session_id);
    assert_eq!(halted.tool_name, input.tool_name);
    assert_eq!(halted.arguments, input.arguments);
    let result = halted.result.expect("halted payload must include result");
    assert!(!result.ok);
    assert_eq!(result.summary, "approval required");
    result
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

#[test]
fn root_passes_all_github_write_tools_unchanged() {
    let host = FakeHost::default();
    let cases = [
        ("github_create_repo", json!({"owner": "acme", "name": "new-repo"})),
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
fn read_only_and_non_github_tools_pass_unchanged_for_children() {
    let host = FakeHost::default();
    let tools = [
        "read_file",
        "post",
        "github_whoami",
        "github_get_file",
        "github_list_prs",
        "github_read_pr",
        "github_list_issues",
        "github_read_issue",
    ];
    for tool_name in tools {
        let input = PreInvokePayload {
            session_id: "worker".to_owned(),
            tool_name: tool_name.to_owned(),
            arguments: json!({"owner": "acme", "repo": "app", "number": 1}),
            result: None,
        };
        assert_pass_unchanged(&input, invoke_gate(&host, input.clone()));
    }
    let list: OpListRes = decode(call(&host, "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert!(list.operations.is_empty());
}

#[test]
fn child_with_repo_grant_passes_repo_a_and_is_gated_for_repo_b() {
    let host = FakeHost::default();
    grant_kinds(
        &host,
        "worker",
        &[
            "github.github_create_pr.acme/repo-a",
            "github.github_create_repo.acme/new-a",
        ],
    );

    let repo_a = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "repo-a", "title": "A", "head": "feat-a"}),
        result: None,
    };
    assert_pass_unchanged(&repo_a, invoke_gate(&host, repo_a.clone()));

    let create_a = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_repo".to_owned(),
        arguments: json!({"owner": "acme", "name": "new-a"}),
        result: None,
    };
    assert_pass_unchanged(&create_a, invoke_gate(&host, create_a.clone()));

    let repo_b = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "repo-b", "title": "B", "head": "feat-b"}),
        result: None,
    };
    let halted = assert_halt_unchanged(&repo_b, invoke_gate(&host, repo_b.clone()));
    assert!(halted.output.contains("pending approval: op "));
    let list: OpListRes = decode(call(&host, "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(list.operations.len(), 1);
    assert_eq!(list.operations[0].kind, "github.github_create_pr.acme/repo-b");
}

#[test]
fn child_without_grant_halts_with_pending_op_targeting_github_invoke_tool() {
    let host = FakeHost::default();
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen_exec = Arc::clone(&seen);
    host.set_executor(Box::new(move |svc, payload| {
        seen_exec.lock().unwrap().push((svc.to_owned(), payload));
        Ok(json!({"ok": true, "summary": "Opened PR #9", "output": "{}"}))
    }));

    let input = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app", "title": "ship", "head": "feat"}),
        result: None,
    };
    let halted = assert_halt_unchanged(&input, invoke_gate(&host, input.clone()));
    let list: OpListRes = decode(call(&host, "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(list.operations.len(), 1);
    let op = &list.operations[0];
    assert!(halted.output.contains(&op.id));
    assert_eq!(op.requested_by, "dyna.ops");
    assert_eq!(op.kind, "github.github_create_pr.acme/app");
    assert_eq!(op.execute_service, services::GITHUB);
    assert_eq!(op.execute_method, "invoke_tool");
    assert_eq!(
        op.args,
        json!({
            "session_id": "worker",
            "tool_name": "github_create_pr",
            "arguments": {"owner": "acme", "repo": "app", "title": "ship", "head": "feat"}
        })
    );
    assert!(seen.lock().unwrap().is_empty());

    let decided: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({"id": &op.id, "decision": "allow", "actor_session": "root"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Done);
    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, services::GITHUB);
    assert_eq!(recorded[0].1, op.args);
}

#[test]
fn unknown_github_tool_and_unknown_session_fail_closed() {
    let host = FakeHost::default();
    let unknown_tool = PreInvokePayload {
        session_id: "worker".to_owned(),
        tool_name: "github_delete_repo".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app"}),
        result: None,
    };
    let halted = assert_halt_unchanged(&unknown_tool, invoke_gate(&host, unknown_tool.clone()));
    assert!(halted.output.contains("pending approval: op "));

    let unknown_session = PreInvokePayload {
        session_id: "ghost".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "acme", "repo": "app"}),
        result: None,
    };
    let denied = assert_halt_unchanged(&unknown_session, invoke_gate(&host, unknown_session.clone()));
    assert!(denied.output.contains("github write denied"));
}
