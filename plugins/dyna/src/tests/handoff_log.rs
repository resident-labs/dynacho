use std::sync::atomic::{AtomicBool, Ordering};

use dyna_room::handoff::{HandoffMark, HandoffMarkersReq, compose_inline};
use nacho_contracts::session::SessionEvent;

use super::*;
use crate::{handoff_log, history};

fn log(host: &FakeHost, session_id: &str, seq: u64, kind: &str, content: &str) -> SessionEvent {
    let event = SessionEvent {
        seq,
        session_id: session_id.to_owned(),
        kind: kind.to_owned(),
        payload: json!({"content": content}),
    };
    host.session_events.lock().unwrap().push(json!(event));
    event
}

#[tokio::test]
async fn orphaned_marker_cannot_claim_an_input_from_the_next_dispatch() {
    let host = FakeHost::default();
    let (prompt, bytes) = compose_inline("Provider context handoff. Old history.", "request");
    log(&host, "s1", 17, "assistant_message", "previous output");
    handoff_log::prepare(&host, "s1", 17, bytes, &prompt)
        .await
        .unwrap();
    handoff_log::reconcile(&host, "s1").await.unwrap();
    log(&host, "s1", 19, "user_message", &prompt);
    assert_eq!(
        handoff_log::mark_for_input(&host, "s1", 19, &prompt)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn running_and_reconciled_reads_use_the_exact_input_and_keep_its_attachment_suffix() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let session = setup_room(&state, &host).await.root_session.id;
    let (prompt, bytes) = compose_inline(
        "Provider context handoff. Old input.",
        "User message:\nnew input",
    );
    handoff_log::prepare(&host, &session, 13, bytes, &prompt)
        .await
        .unwrap();
    log(&host, &session, 19, "context_message", "not the user input");
    let event = log(
        &host,
        &session,
        22,
        "user_message",
        &format!("{prompt}\n\n[Attachments: a.md]"),
    );
    let req = || HandoffMarkersReq {
        session_id: session.clone(),
        seqs: vec![13, 19, 22],
    };
    let want = [HandoffMark {
        seq: 22,
        prefix_bytes: bytes,
    }];
    assert_eq!(
        handoff_log::get_marks(&host, req()).await.unwrap().marks,
        want
    );
    let kind = history::visible_kind(&event).unwrap();
    let rendered = history::visible_text(&host, &session, &event, kind)
        .await
        .unwrap();
    assert_eq!(rendered, "User message:\nnew input\n\n[Attachments: a.md]");
    handoff_log::reconcile(&host, &session).await.unwrap();
    *host.get_events_fails.lock().unwrap() = true;
    assert_eq!(
        handoff_log::get_marks(&host, req()).await.unwrap().marks,
        want
    );
}

struct ReconcileAfterFirstMarkerRead<'a> {
    host: &'a FakeHost,
    session: &'a str,
    reconciled: AtomicBool,
}

impl Host for ReconcileAfterFirstMarkerRead<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            let marker_read = (service, method) == (services::STORAGE, "kv_get")
                && input["namespace"] == store::NS_SESS
                && input["key"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("handoff_"));
            let result = self.host.call(service, method, input).await?;
            if marker_read && !self.reconciled.swap(true, Ordering::Relaxed) {
                handoff_log::reconcile(self.host, self.session).await?;
            }
            Ok(result)
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.host.emit(topic, data)
    }
}

#[tokio::test]
async fn reconciliation_between_marker_reads_never_hides_a_verified_handoff() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let session = setup_room(&state, &host).await.root_session.id;
    let (prompt, bytes) = compose_inline("Provider context handoff. Old history.", "request");
    log(&host, &session, 8, "user_message", &prompt);
    for batch in [true, false] {
        handoff_log::prepare(&host, &session, 5, bytes, &prompt)
            .await
            .unwrap();
        host.kv.lock().unwrap().remove(&(
            store::NS_SESS.to_owned(),
            format!("handoff_mark/{session}/8"),
        ));
        let racing = ReconcileAfterFirstMarkerRead {
            host: &host,
            session: &session,
            reconciled: AtomicBool::new(false),
        };
        if batch {
            let req = HandoffMarkersReq {
                session_id: session.clone(),
                seqs: vec![8],
            };
            let result = handoff_log::get_marks(&racing, req).await.unwrap();
            assert_eq!(
                result.marks,
                [HandoffMark {
                    seq: 8,
                    prefix_bytes: bytes
                }]
            );
        } else {
            let mark = handoff_log::mark_for_input(&racing, &session, 8, &prompt)
                .await
                .unwrap();
            assert_eq!(mark, Some(bytes));
        }
        assert!(racing.reconciled.load(Ordering::Relaxed));
    }
}

#[tokio::test]
async fn failed_log_read_does_not_retire_the_pending_marker() {
    let host = FakeHost::default();
    let (prompt, bytes) = compose_inline("Provider context handoff. Old history.", "request");
    handoff_log::prepare(&host, "s1", 5, bytes, &prompt)
        .await
        .unwrap();
    log(&host, "s1", 8, "user_message", &prompt);
    *host.get_events_fails.lock().unwrap() = true;
    assert!(handoff_log::reconcile(&host, "s1").await.is_err());
    *host.get_events_fails.lock().unwrap() = false;
    handoff_log::reconcile(&host, "s1").await.unwrap();
    assert_eq!(
        handoff_log::mark_for_input(&host, "s1", 8, &prompt)
            .await
            .unwrap(),
        Some(bytes)
    );
}

#[tokio::test]
async fn short_nonempty_pages_still_reach_the_newest_events_and_pending_marker() {
    let host = FakeHost {
        get_events_page_limit: Some(1),
        ..FakeHost::default()
    };
    let genuine = "genuine request from the second short page";
    let (prompt, bytes) = compose_inline("Provider context handoff. Synthetic context.", genuine);
    handoff_log::prepare(&host, "s1", 4, bytes, &prompt)
        .await
        .unwrap();
    log(&host, "s1", 7, "assistant_message", "first short page");
    log(&host, "s1", 9, "user_message", &prompt);
    log(
        &host,
        "s1",
        14,
        "assistant_message",
        "newest reply from the last short page",
    );

    let request: RunTurnReq = decode(json!({
        "session_id":"s1", "prompt":"continue", "model_config":{"provider":"mock", "model":"mock"}
    }))
    .unwrap();
    let context = crate::handoff_context::select(&host, &request, 4, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(context.tail_seq, 14);
    assert!(
        context
            .prompt
            .contains("newest reply from the last short page")
    );
    assert_eq!(context.prompt.matches(genuine).count(), 1);
    assert!(!context.prompt.contains("Synthetic context."));
}

#[tokio::test]
async fn later_handoff_pages_past_a_thousand_events_and_keeps_the_genuine_request_once() {
    let host = FakeHost::default();
    log(&host, "s1", 1, "user_message", "original request on A");
    for seq in 2..=1100 {
        log(&host, "s1", seq, "context_message", "hidden input");
    }
    let genuine = "genuine request on B with literal User message:";
    let (prompt, bytes) = compose_inline("Provider context handoff. Synthetic A context.", genuine);
    handoff_log::prepare(&host, "s1", 1100, bytes, &prompt)
        .await
        .unwrap();
    log(&host, "s1", 1102, "user_message", &prompt);
    log(&host, "s1", 1103, "tool_result", "unrelated tool");
    log(&host, "s1", 1104, "assistant_message", "latest reply on B");
    handoff_log::reconcile(&host, "s1").await.unwrap();
    let request: RunTurnReq = serde_json::from_value(json!({
        "session_id":"s1","prompt":"continue on C",
        "model_config":{"provider":"mock","model":"mock"}
    }))
    .unwrap();
    let context = crate::handoff_context::select(&host, &request, 0, None)
        .await
        .unwrap()
        .unwrap();
    let (selected, input) =
        dyna_room::handoff::split_marked_input(&context.prompt, context.prefix_bytes).unwrap();
    assert_eq!(context.tail_seq, 1104);
    assert_eq!(input, request.prompt);
    assert_eq!(selected.matches(genuine).count(), 1);
    assert!(selected.contains("latest reply on B"));
    assert!(!selected.contains("Synthetic A context."));
    assert!(!selected.contains("hidden input"));
}
