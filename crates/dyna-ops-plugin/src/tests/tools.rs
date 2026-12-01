use super::*;
use crate::tools;

fn invoke(host: &FakeHost, session: &str, args: Value) -> Result<Value, HostError> {
    call(
        host,
        "invoke_tool",
        json!({"tool_name": "op", "session_id": session, "arguments": args}),
    )
}

#[test]
fn tool_is_defined_with_every_action() {
    let defs = tools::tool_defs();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].name, "op");
    assert_eq!(
        defs[0].parameters["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
}

#[test]
fn empty_or_unknown_session_is_refused() {
    let host = FakeHost::default();
    for session in ["", "nobody"] {
        for args in [
            json!({"action": "decide", "id": "x", "decision": "allow"}),
            json!({"action": "grant", "session": "worker", "kinds": ["a.b"]}),
            json!({"action": "revoke", "session": "worker", "kinds": ["a.b"]}),
        ] {
            assert_eq!(
                invoke(&host, session, args).unwrap_err().code,
                "session_not_found"
            );
        }
    }
}

#[test]
fn root_grants_through_the_tool_and_worker_sees_it() {
    let host = FakeHost::default();
    let res: nacho_contracts::tools::InvokeToolRes = decode(
        invoke(
            &host,
            "root",
            json!({"action": "grant", "session": "worker", "kinds": ["github.edit"]}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    let who: nacho_contracts::tools::InvokeToolRes =
        decode(invoke(&host, "worker", json!({"action": "authority"})).unwrap()).unwrap();
    assert!(who.output.contains("github.edit"));
}

#[test]
fn a_worker_cannot_decide_others_through_the_tool() {
    let host = FakeHost::default();
    let res: nacho_contracts::tools::InvokeToolRes = decode(
        invoke(
            &host,
            "worker",
            json!({"action": "grant", "session": "sibling", "kinds": ["a.b"]}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(!res.ok && res.summary.contains("forbidden"));
}

#[test]
fn ask_through_the_tool_returns_who_the_question_waits_on() {
    let host = FakeHost::default();
    let res: nacho_contracts::tools::InvokeToolRes = decode(
        invoke(
            &host,
            "worker",
            json!({"action": "ask", "text": "deploy now?", "meanwhile": "testing"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok, "{}", res.output);
    let out: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(out["waiting_on"], "lead");
    assert_eq!(out["question"]["session_id"], "worker");
}
