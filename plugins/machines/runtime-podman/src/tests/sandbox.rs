use dyna_compute_hosts_contracts::ComputeHost;
use nacho_contracts::services;
use sandbox_contracts::{
    METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureRes,
};
use serde_json::{Value, json};

use super::{FakeHost, call, decode, ssh_host};

fn set_reply(host: &FakeHost, suffix: &str, status: u16, body: &Value) {
    host.box_http_replies
        .lock()
        .unwrap()
        .insert(suffix.to_owned(), (status, body.to_string()));
}

#[test]
fn sandbox_ensure_wakes_box_and_returns_generic_metadata() {
    let host = ssh_host("ovh-rise5", "dyna@ovh-rise5");
    let res: SandboxEnsureRes = decode(
        call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-sb" })).expect("ensure"),
    )
    .unwrap();
    assert_eq!(res.session_id, "s-sb");
    assert_eq!(res.runtime_id, "podman");
    assert!(res.ready);
    assert!(res.detail.as_deref().unwrap_or_default().contains("ovh-rise5"));
}

#[test]
fn sandbox_list_tools_and_invoke_tool_forward_to_box_tools_service() {
    let host = FakeHost::default();
    let list_suffix = format!("/service/{}/list_defs", services::TOOLS);
    let invoke_suffix = format!("/service/{}/invoke", services::TOOLS);
    let list_reply = json!({ "tools": [{ "name": "read_file" }] });
    let invoke_reply = json!({ "ok": true, "summary": "ok", "output": "contents" });
    set_reply(&host, &list_suffix, 200, &list_reply);
    set_reply(&host, &invoke_suffix, 200, &invoke_reply);

    let listed = call(
        &host,
        METHOD_SANDBOX_LIST_TOOLS,
        json!({ "session_id": "s-tools" }),
    )
    .expect("list_tools");
    assert_eq!(listed, list_reply);

    let invoked = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({
            "session_id": "s-tools",
            "tool_name": "read_file",
            "arguments": { "path": "/box/workspace/README.md" }
        }),
    )
    .expect("invoke_tool");
    assert_eq!(invoked, invoke_reply);
}

#[test]
fn sandbox_capacity_sums_eligible_host_slots_and_counts_active_boxes() {
    let host = FakeHost::default();
    *host.compute_hosts.lock().unwrap() = vec![
        ComputeHost {
            id: "home-1".to_owned(),
            label: "Home".to_owned(),
            cpu_milli_total: 8000,
            cpu_milli_free: 6000,
            memory_mb_total: 16384,
            memory_mb_free: 10000,
            agents_enabled: true,
            reachable: true,
        },
        ComputeHost {
            id: "offline-1".to_owned(),
            label: "Offline".to_owned(),
            cpu_milli_total: 8000,
            cpu_milli_free: 8000,
            memory_mb_total: 16384,
            memory_mb_free: 16384,
            agents_enabled: true,
            reachable: false,
        },
        ComputeHost {
            id: "no-agents".to_owned(),
            label: "Build Only".to_owned(),
            cpu_milli_total: 8000,
            cpu_milli_free: 8000,
            memory_mb_total: 16384,
            memory_mb_free: 16384,
            agents_enabled: false,
            reachable: true,
        },
    ];
    let _ = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-cap" })).expect("wake");

    let cap: SandboxCapacityRes =
        decode(call(&host, METHOD_SANDBOX_CAPACITY, Value::Null).expect("capacity")).unwrap();
    assert_eq!(
        cap,
        SandboxCapacityRes {
            available_slots: Some(2),
            active_sessions: 1,
            healthy: true,
        }
    );
}
