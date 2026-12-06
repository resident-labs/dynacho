use super::climb::{named_host, notices_to};
use super::*;
use crate::models::QuestionRecord;

fn ask(host: &FakeHost, session: &str, text: &str) -> QuestionAskRes {
    decode(
        call(
            host,
            "question_ask",
            json!({"room_id": "r1", "actor_session": session, "text": text, "meanwhile": "waiting"}),
        )
        .unwrap(),
    )
    .unwrap()
}

fn link(host: &FakeHost, method: &str, session: &str, payload: Value) -> Result<Value, HostError> {
    call(
        host,
        method,
        json!({"session_id": session, "room_id": "r1", "payload": payload}),
    )
}

fn last_hold_label(host: &FakeHost) -> String {
    let holds = host.holds.lock().unwrap_or_else(|e| e.into_inner());
    holds.last().unwrap()["label"].as_str().unwrap().to_owned()
}

fn pending_count(host: &FakeHost) -> String {
    host.select_room(Some("r1"));
    let panel = call(
        host,
        "render_ui",
        json!({"slot": "dyna_rooms_details_panel"}),
    )
    .unwrap();
    panel["root"]["children"][0]["children"][0]["children"][1]["value"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn waiting_on(host: &FakeHost, id: &str) -> String {
    let got: QuestionAskRes =
        decode(link(host, "link_op", "root", json!({"action": "get", "id": id})).unwrap()).unwrap();
    got.waiting_on
}

#[test]
fn a_workers_question_waits_on_its_lead_and_not_on_root_or_the_owner() {
    let host = FakeHost::default();
    let asked = ask(&host, "worker", "deploy now?");
    assert_eq!(asked.waiting_on, "lead");
    assert!(last_hold_label(&host).starts_with("Waiting on lead: deploy now?"));
    assert!(notices_to(&host, Some("lead"))[0].contains("worker asks: deploy now?"));
    assert!(notices_to(&host, Some("root")).is_empty());
    assert_eq!(pending_count(&host), "0");
}

#[test]
fn the_lead_answers_and_the_asker_is_released_and_told_who_answered() {
    let host = named_host();
    let id = ask(&host, "worker", "deploy now?").question.id;
    let answer = json!({"action": "answer", "id": id, "text": "yes"});
    assert_eq!(
        link(&host, "link_op", "sibling", answer.clone())
            .unwrap_err()
            .code,
        "forbidden"
    );
    let done: QuestionAnswerRes = decode(link(&host, "link_op", "lead", answer).unwrap()).unwrap();
    assert_eq!(done.question.state, QuestionState::Answered);
    assert_eq!(done.question.decided_by, Some(Principal::session("lead")));
    assert!(host.holds.lock().unwrap().is_empty());
    assert_eq!(
        notices_to(&host, Some("worker")),
        vec![format!("Lead One answered question {id}: yes")]
    );
    assert!(host.activity.lock().unwrap().is_empty());
}

#[test]
fn a_forward_moves_the_question_up_and_tells_the_asker_and_the_next_session() {
    let host = named_host();
    let id = ask(&host, "worker", "deploy now?").question.id;
    let forward = json!({"action": "forward", "id": id, "reason": "not mine"});
    let moved: QuestionAskRes =
        decode(link(&host, "link_question", "lead", forward).unwrap()).unwrap();
    assert_eq!(moved.waiting_on, "Boss");
    assert_eq!(moved.question.chain.len(), 1);
    assert_eq!(waiting_on(&host, &id), "Boss");
    assert!(notices_to(&host, Some("root"))[0].contains("forwarded by Lead One: not mine"));
    assert_eq!(
        notices_to(&host, Some("worker")),
        vec!["Lead One forwarded your question to Boss".to_owned()]
    );
    assert!(host.activity.lock().unwrap().is_empty());
    assert!(last_hold_label(&host).starts_with("Waiting on Boss:"));
    assert_eq!(pending_count(&host), "0");
}

#[test]
fn only_what_root_forwards_reaches_the_owner_who_answers_but_cannot_forward() {
    let host = FakeHost::default();
    let id = ask(&host, "worker", "deploy now?").question.id;
    link(
        &host,
        "link_op",
        "lead",
        json!({"action": "decide", "id": id, "decision": "forward"}),
    )
    .unwrap();
    let up = json!({"action": "decide", "id": id, "decision": "forward"});
    link(&host, "link_op", "root", up.clone()).unwrap();
    assert_eq!(waiting_on(&host, &id), "the owner");
    assert_eq!(pending_count(&host), "1");
    assert!(notices_to(&host, None)[0].contains("it waits for the owner"));
    assert_eq!(
        link(&host, "link_op", "root", up).unwrap_err().code,
        "forbidden"
    );
    let done: QuestionAnswerRes =
        decode(call(&host, "question_answer", json!({"id": id, "text": "go"})).unwrap()).unwrap();
    assert_eq!(done.question.decided_by, Some(Principal::Owner));
    assert_eq!(
        notices_to(&host, Some("worker")).last().unwrap(),
        &format!("Owner answered question {id}: go")
    );
}

#[test]
fn the_owner_can_answer_a_question_that_waits_on_a_session() {
    let host = FakeHost::default();
    let id = ask(&host, "worker", "deploy now?").question.id;
    let done = call(&host, "question_answer", json!({"id": id, "text": "go"}));
    assert!(done.is_ok());
}

#[test]
fn allow_and_deny_do_not_apply_to_a_question() {
    let host = FakeHost::default();
    let id = ask(&host, "worker", "deploy now?").question.id;
    for decision in ["allow", "deny"] {
        let refused = link(
            &host,
            "link_op",
            "lead",
            json!({"action": "decide", "id": id, "decision": decision}),
        );
        let err = refused.unwrap_err();
        assert_eq!(err.code, "invalid_input");
        assert!(err.message.contains("op answer"));
    }
}

#[test]
fn when_the_decider_closes_the_next_session_up_is_woken_and_the_hold_follows() {
    let host = FakeHost::default();
    ask(&host, "worker", "deploy now?");
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "root", "parent": null, "state": "open"}}),
        json!({"session": {"id": "lead", "parent": "root", "state": "closed"}}),
        json!({"session": {"id": "worker", "parent": "lead", "state": "open"}}),
    ];
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({"room_id": "r1", "closed": ["lead"]}),
    ));
    assert!(notices_to(&host, Some("root"))[0].contains("worker asks: deploy now?"));
    assert!(last_hold_label(&host).starts_with("Waiting on root:"));
}

#[test]
fn a_roots_own_question_goes_straight_to_the_owner() {
    let host = FakeHost::default();
    let asked = ask(&host, "root", "which region?");
    assert_eq!(asked.waiting_on, "the owner");
    assert_eq!(pending_count(&host), "1");
}

#[test]
fn list_shows_what_waits_on_the_caller_and_only_the_asker_withdraws() {
    let host = FakeHost::default();
    let id = ask(&host, "worker", "deploy now?").question.id;
    let listed = |session: &str| -> usize {
        let res: OpListRes =
            decode(link(&host, "link_op", session, json!({"action": "list"})).unwrap()).unwrap();
        res.questions.len()
    };
    assert_eq!(
        (listed("lead"), listed("sibling"), listed("root")),
        (1, 0, 0)
    );
    let withdraw = json!({"action": "withdraw", "id": id});
    assert_eq!(
        link(&host, "link_op", "lead", withdraw.clone())
            .unwrap_err()
            .code,
        "forbidden"
    );
    link(&host, "link_op", "worker", withdraw).unwrap();
    assert_eq!(listed("lead"), 0);
    assert!(host.holds.lock().unwrap().is_empty());
}

#[test]
fn a_record_stored_before_chains_still_decodes() {
    let old = json!({
        "id": "q_r1_1", "room_id": "r1", "session_id": "worker", "text": "t",
        "meanwhile": "m", "state": "pending", "asked_at_ms": 1
    });
    let record: QuestionRecord = serde_json::from_value(old).unwrap();
    assert!(record.chain.is_empty());
    assert_eq!(record.decided_by, None);
}

#[test]
fn a_replayed_ask_does_not_wake_the_decider_again() {
    let host = FakeHost::default();
    let ask_once = || -> QuestionAskRes {
        decode(
            call(
                &host,
                "question_ask",
                json!({"room_id": "r1", "actor_session": "worker", "text": "deploy now?", "meanwhile": "waiting", "client_id": "c1"}),
            )
            .unwrap(),
        )
        .unwrap()
    };
    let first = ask_once();
    let second = ask_once();
    assert_eq!(second.question.id, first.question.id);
    assert_eq!(second.waiting_on, "lead");
    assert_eq!(notices_to(&host, Some("lead")).len(), 1);
}
