use nacho_contracts::tools::InvokeToolRes;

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

#[test]
fn question_get_uses_the_callers_room() {
    let host = FakeHost::default();
    let foreign_rooms = [
        ("r2", "other-root"),
        (" r1 ", "padded-root"),
        (" ", "space-root"),
    ];
    host.sessions.lock().unwrap().extend(foreign_rooms.map(
        |(scope_id, id)| json!({"scope_id": scope_id, "session": {"id": id, "state": "open"}}),
    ));
    let asked: InvokeToolRes = decode(
        invoke(
            &host,
            "worker",
            json!({"action": "ask", "text": "deploy now?", "meanwhile": "testing"}),
        )
        .unwrap(),
    )
    .unwrap();
    let asked: QuestionAskRes = serde_json::from_str(&asked.output).unwrap();
    call(
        &host,
        "question_answer",
        json!({"id": asked.question.id, "actor_session": "lead", "text": "approved"}),
    )
    .unwrap();

    let get = json!({"action": "get", "id": asked.question.id});
    let spoofed = json!({
        "action": "get", "id": asked.question.id, "room_id": "r1", "actor_session": "worker"
    });
    for (scope_id, session) in foreign_rooms {
        let denied: InvokeToolRes =
            decode(invoke(&host, session, spoofed.clone()).unwrap()).unwrap();
        assert!(
            !denied.ok,
            "foreign room {scope_id:?} could read the answer"
        );
        assert_eq!(denied.summary, "error [forbidden]");
    }

    let same_room: InvokeToolRes = decode(invoke(&host, "worker", get.clone()).unwrap()).unwrap();
    assert!(same_room.ok);
    let question: QuestionAskRes = serde_json::from_str(&same_room.output).unwrap();
    assert_eq!(question.question.answer, "approved");

    let owner: QuestionAskRes = decode(
        call(
            &host,
            "link_op",
            json!({"session_id": "", "room_id": "", "payload": get}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(owner.question.answer, "approved");
}
