use serde_json::json;

use crate::{
    ERR_NEEDS_VM, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SANDBOX_ROUTER_SERVICE, SandboxCapacityRes, SandboxEnsureReq,
    SandboxEnsureRes, SandboxListToolsReq, SandboxTier,
};

#[test]
fn sandbox_ensure_roundtrip_preserves_fields() {
    let req = SandboxEnsureReq {
        session_id: "s-1".to_owned(),
    };
    let raw = serde_json::to_value(&req).unwrap();
    assert_eq!(raw, json!({ "session_id": "s-1" }));
    assert_eq!(serde_json::from_value::<SandboxEnsureReq>(raw).unwrap(), req);

    let res = SandboxEnsureRes {
        session_id: "s-1".to_owned(),
        runtime_id: "podman".to_owned(),
        ready: true,
        detail: Some("nacho-box-s1 on local".to_owned()),
    };
    let raw_res = serde_json::to_value(&res).unwrap();
    assert_eq!(
        serde_json::from_value::<SandboxEnsureRes>(raw_res).unwrap(),
        res
    );

    let minimal = SandboxEnsureRes {
        session_id: "s-2".to_owned(),
        runtime_id: "boat".to_owned(),
        ready: true,
        detail: None,
    };
    let raw_min = serde_json::to_value(&minimal).unwrap();
    assert!(raw_min.get("detail").is_none());
    assert_eq!(
        serde_json::from_value::<SandboxEnsureRes>(raw_min).unwrap(),
        minimal
    );
}

#[test]
fn sandbox_list_tools_and_capacity_roundtrip() {
    let list_req = SandboxListToolsReq {
        session_id: "s-3".to_owned(),
    };
    let raw_list = serde_json::to_value(&list_req).unwrap();
    assert_eq!(
        serde_json::from_value::<SandboxListToolsReq>(raw_list).unwrap(),
        list_req
    );

    let cap = SandboxCapacityRes {
        available_slots: Some(4),
        active_sessions: 2,
        healthy: true,
    };
    let raw_cap = serde_json::to_value(&cap).unwrap();
    assert_eq!(
        serde_json::from_value::<SandboxCapacityRes>(raw_cap).unwrap(),
        cap
    );

    let empty_cap: SandboxCapacityRes = serde_json::from_value(json!({})).unwrap();
    assert_eq!(empty_cap, SandboxCapacityRes::default());
}

#[test]
fn contract_constants_match_service_and_method_names() {
    assert_eq!(SANDBOX_ROUTER_SERVICE, "service.sandbox_router");
    assert_eq!(METHOD_SANDBOX_ENSURE, "sandbox_ensure");
    assert_eq!(METHOD_SANDBOX_LIST_TOOLS, "sandbox_list_tools");
    assert_eq!(METHOD_SANDBOX_INVOKE_TOOL, "sandbox_invoke_tool");
    assert_eq!(METHOD_SANDBOX_CAPACITY, "sandbox_capacity");
    assert_eq!(ERR_NEEDS_VM, "needs_vm");
    assert_eq!(SandboxTier::default(), SandboxTier::Vm);
    assert_eq!(
        serde_json::to_value(SandboxTier::Isolate).unwrap(),
        json!("isolate")
    );
    assert_eq!(
        serde_json::from_value::<SandboxTier>(json!("vm")).unwrap(),
        SandboxTier::Vm
    );
}
