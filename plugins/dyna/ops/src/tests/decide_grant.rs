use super::*;

fn submit_host_exec(host: &FakeHost, requester: &str, cmd: &str) -> OpSubmitRes {
    decode(
        call(
            host,
            "op_submit",
            json!({
                "plugin_id": "dyna.jobs",
                "kind": "host.exec.ovh",
                "room_id": "r1",
                "actor": {"kind": "session", "session": requester},
                "class": "delegated",
                "args": {"command": cmd},
                "execute_service": "service.dyna_jobs"
            }),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn allow_with_grant_from_root_grants_exact_kind_for_subsequent_submits() {
    let host = FakeHost::default();
    let first = submit_host_exec(&host, "worker", "uname -a");
    assert_eq!(first.operation.state, OpState::Pending);

    let decided: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({
                "id": first.operation.id,
                "decision": "allow",
                "actor_session": "root",
                "grant": true
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Done);

    let second = submit_host_exec(&host, "worker", "uptime");
    assert_eq!(second.operation.state, OpState::Done);

    let other: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.jobs",
                "kind": "host.exec.other",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "class": "delegated",
                "args": {"command": "uptime"},
                "execute_service": "service.dyna_jobs"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(other.operation.state, OpState::Pending);
}

#[test]
fn allow_with_grant_from_parent_and_owner_grants_exact_kind() {
    let host = FakeHost::default();
    call(
        &host,
        "link_op",
        json!({
            "session_id": "root",
            "room_id": "r1",
            "payload": {"action": "grant", "session": "lead", "kinds": ["host.exec.ovh"]}
        }),
    )
    .unwrap();

    let first = submit_host_exec(&host, "worker", "ls");
    assert_eq!(first.operation.state, OpState::Pending);
    let decided: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({
                "id": first.operation.id,
                "decision": "allow",
                "actor_session": "lead",
                "grant": true
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Done);
    assert_eq!(
        submit_host_exec(&host, "worker", "pwd").operation.state,
        OpState::Done
    );

    let host_owner = FakeHost::default();
    let req = submit_host_exec(&host_owner, "worker", "ls");
    let owner_decided: OpDecideRes = decode(
        call(
            &host_owner,
            "op_decide",
            json!({
                "id": req.operation.id,
                "decision": "allow",
                "grant": true
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(owner_decided.operation.state, OpState::Done);
    assert_eq!(
        submit_host_exec(&host_owner, "worker", "pwd")
            .operation
            .state,
        OpState::Done
    );
}

#[test]
fn allow_without_grant_leaves_subsequent_submit_pending() {
    let host = FakeHost::default();
    let first = submit_host_exec(&host, "worker", "uname -a");
    let decided: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({
                "id": first.operation.id,
                "decision": "allow",
                "actor_session": "root"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Done);

    let second = submit_host_exec(&host, "worker", "uptime");
    assert_eq!(second.operation.state, OpState::Pending);
}

#[test]
fn deny_or_forward_with_grant_returns_invalid_input() {
    let host = FakeHost::default();
    let req = submit_host_exec(&host, "worker", "uname -a");
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({
                "id": req.operation.id,
                "decision": "deny",
                "actor_session": "root",
                "grant": true
            }),
        )
        .unwrap_err()
        .code,
        "invalid_input"
    );
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({
                "id": req.operation.id,
                "decision": "forward",
                "actor_session": "root",
                "grant": true
            }),
        )
        .unwrap_err()
        .code,
        "invalid_input"
    );
}
