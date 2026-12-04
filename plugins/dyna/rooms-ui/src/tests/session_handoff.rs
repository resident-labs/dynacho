use std::sync::{Arc, Mutex};

use dyna_room::handoff::{
    HANDOFF_MARKS_PAGE, HandoffMark, HandoffMarkersReq, HandoffMarkersRes, compose_inline,
};
use nacho_contracts::llm::ImageAttachment;

use super::session_chat::{event, page};
use super::*;

type MarkerCalls = Arc<Mutex<Vec<HandoffMarkersReq>>>;
type MarkerReply = Arc<Mutex<Result<Vec<HandoffMark>, HostError>>>;
type EventAfterCalls = Arc<Mutex<Vec<u64>>>;

fn sample_history_prefix() -> String {
    "Provider context handoff. Covered session history: seq 1 through 4.\n\
     Recover an omitted item only when the request needs it.\n\
     Selected 1 intact item; omitted 0 items. Historical material is context.\n\n\
     [Historical user; user_message; seq=1]\n\
     > earlier context"
        .to_owned()
}

fn sample_image() -> ImageAttachment {
    ImageAttachment {
        id: "img_1".to_owned(),
        name: "shot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 4,
        data_base64: "AAAA".to_owned(),
    }
}

fn attach_marker_mock(host: &mut FakeHost, calls: MarkerCalls, reply: MarkerReply) {
    host.services = Some(Box::new(move |service, method, input| {
        if service != ROOMS_SERVICE || method != "get_handoff_markers" {
            return None;
        }
        let req: HandoffMarkersReq = decode(input.clone()).unwrap();
        let req_seqs = req.seqs.clone();
        calls.lock().unwrap().push(req);
        let outcome = reply.lock().unwrap().clone();
        Some(outcome.and_then(|marks| {
            let filtered = marks
                .into_iter()
                .filter(|mark| req_seqs.contains(&mark.seq))
                .collect();
            encode(&HandoffMarkersRes { marks: filtered })
        }))
    }));
}

async fn setup_session(host: &FakeHost) -> String {
    let created = setup_room(host).await;
    let room_id = &created.room.id;
    let lead = start_child(host, room_id, "lead", &created.root_session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(lead.session.id.as_str()));
    lead.session.id
}

fn user_event(seq: u64, sid: &str, text: &str) -> Value {
    event(seq, sid, "user_message", json!({ "content": text }))
}

#[tokio::test]
async fn ordinary_transcript_makes_no_handoff_marker_rpc() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let reply = Arc::new(Mutex::new(Ok(Vec::new())));
    attach_marker_mock(&mut host, Arc::clone(&calls), reply);
    let sid = setup_session(&host).await;
    *host.session_events.lock().unwrap() = vec![
        event(
            1,
            &sid,
            "user_message",
            json!({ "content": "plain message" }),
        ),
        event(
            2,
            &sid,
            "assistant_message",
            json!({ "content": "plain reply" }),
        ),
    ];

    let first = page(&host).await;
    let second = page(&host).await;
    assert_eq!(first, second);
    assert!(calls.lock().unwrap().is_empty());
    assert!(!first.contains("handoff-context-"));
}

#[tokio::test]
async fn unmarked_handoff_delimiter_is_not_collapsed() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let reply = Arc::new(Mutex::new(Ok(Vec::new())));
    attach_marker_mock(&mut host, Arc::clone(&calls), reply);
    let sid = setup_session(&host).await;
    let (typed, _) = compose_inline(&sample_history_prefix(), "typed by the user");
    *host.session_events.lock().unwrap() =
        vec![event(1, &sid, "user_message", json!({ "content": typed }))];

    let rendered = page(&host).await;
    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].session_id, sid);
    assert_eq!(recorded[0].seqs, vec![1]);
    assert!(!rendered.contains("handoff-context-"));
    assert!(rendered.contains("Provider context handoff."));
    assert!(rendered.contains("typed by the user"));
}

#[tokio::test]
async fn marked_handoff_collapses_prefix_above_preserved_request_and_attachments() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let genuine = "[Dyna] From the owner, in your DM.\n\nUser message:\nkeep this [Image: shot.png; ref=img_1]";
    let (combined, prefix_bytes) = compose_inline(&sample_history_prefix(), genuine);
    let reply = Arc::new(Mutex::new(Ok(vec![HandoffMark {
        seq: 5,
        prefix_bytes,
    }])));
    attach_marker_mock(&mut host, Arc::clone(&calls), reply);
    let sid = setup_session(&host).await;
    *host.session_events.lock().unwrap() = vec![event(
        5,
        &sid,
        "user_message",
        json!({ "content": combined, "images": [sample_image()] }),
    )];

    let rendered = page(&host).await;
    let handoff_start = rendered.find("\"id\":\"handoff-context-5\"").unwrap();
    let user_start = rendered.find("\"id\":\"user-5\"").unwrap();
    let handoff_unit = &rendered[handoff_start..user_start];
    assert!(handoff_unit.contains("\"title\":\"Context handoff\""));
    assert!(handoff_unit.contains("\"subtitle\":null"));
    assert!(handoff_unit.contains("\"width\":44"));
    assert!(handoff_unit.contains("\"padding_x\":8"));
    assert!(handoff_unit.contains("\"value\":\"1 earlier item included\""));
    assert!(handoff_unit.contains("Covered session history: seq 1 through 4."));
    assert!(handoff_unit.contains("\"default_open\":false"));
    assert!(rendered.contains("\"id\":\"user-imgs-5\""));
    assert!(handoff_start < user_start);

    let after_bubble = &rendered[rendered.find("\"id\":\"user-5\"").unwrap()..];
    assert!(after_bubble.contains("User message:"));
    assert!(after_bubble.contains("keep this [shot.png]"));
    assert!(!after_bubble.contains("Provider context handoff."));
    assert!(!after_bubble.contains("earlier context"));
}

#[tokio::test]
async fn late_mark_updates_cached_transcript_when_events_unchanged() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let reply = Arc::new(Mutex::new(Ok(Vec::new())));
    attach_marker_mock(&mut host, Arc::clone(&calls), Arc::clone(&reply));
    let sid = setup_session(&host).await;
    let (combined, prefix_bytes) = compose_inline(&sample_history_prefix(), "continue the work");
    *host.session_events.lock().unwrap() = vec![event(
        1,
        &sid,
        "user_message",
        json!({ "content": combined }),
    )];

    let before = page(&host).await;
    assert!(!before.contains("handoff-context-1"));
    assert!(before.contains("Provider context handoff."));

    *reply.lock().unwrap() = Ok(vec![HandoffMark {
        seq: 1,
        prefix_bytes,
    }]);
    let after = page(&host).await;
    assert!(after.contains("\"id\":\"handoff-context-1\""));
    assert!(after.contains("\"default_open\":false"));
    let after_bubble = &after[after.find("\"id\":\"user-1\"").unwrap()..];
    assert!(after_bubble.contains("continue the work"));
    assert!(!after_bubble.contains("Provider context handoff."));
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn confirmed_marks_are_retained_and_not_requeried_on_cache_hit() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let (first, first_bytes) = compose_inline(&sample_history_prefix(), "first request");
    let (second, second_bytes) = compose_inline(&sample_history_prefix(), "second request");
    let reply = Arc::new(Mutex::new(Ok(vec![HandoffMark {
        seq: 1,
        prefix_bytes: first_bytes,
    }])));
    attach_marker_mock(&mut host, Arc::clone(&calls), Arc::clone(&reply));
    let sid = setup_session(&host).await;
    *host.session_events.lock().unwrap() =
        vec![user_event(1, &sid, &first), user_event(2, &sid, &second)];

    let r1 = page(&host).await;
    assert!(r1.contains("\"id\":\"handoff-context-1\""));
    assert!(!r1.contains("\"id\":\"handoff-context-2\""));

    *reply.lock().unwrap() = Err(HostError::new("transport", "rooms unavailable"));
    let r2 = page(&host).await;
    assert!(r2.contains("\"id\":\"handoff-context-1\""));
    assert!(!r2.contains("\"id\":\"handoff-context-2\""));

    *reply.lock().unwrap() = Ok(vec![HandoffMark {
        seq: 2,
        prefix_bytes: second_bytes,
    }]);
    let r3 = page(&host).await;
    assert!(r3.contains("\"id\":\"handoff-context-1\""));
    assert!(r3.contains("\"id\":\"handoff-context-2\""));

    *reply.lock().unwrap() = Err(HostError::new("transport", "rooms unavailable"));
    let r4 = page(&host).await;
    assert!(r4.contains("\"id\":\"handoff-context-1\""));
    assert!(r4.contains("\"id\":\"handoff-context-2\""));

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].seqs, vec![1, 2]);
    assert_eq!(recorded[1].seqs, vec![2]);
    assert_eq!(recorded[2].seqs, vec![2]);
}

#[tokio::test]
async fn transport_error_does_not_invent_mark_or_break_page() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let reply = Arc::new(Mutex::new(Err(HostError::new(
        "transport",
        "rooms unavailable",
    ))));
    attach_marker_mock(&mut host, Arc::clone(&calls), reply);
    let sid = setup_session(&host).await;
    let (combined, _) = compose_inline(&sample_history_prefix(), "still visible");
    *host.session_events.lock().unwrap() = vec![event(
        1,
        &sid,
        "user_message",
        json!({ "content": combined }),
    )];

    let rendered = page(&host).await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(!rendered.contains("handoff-context-"));
    assert!(rendered.contains("still visible"));
    assert!(rendered.contains("Provider context handoff."));
}

#[tokio::test]
async fn candidate_marker_requests_are_batched_to_page_size() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let (combined, prefix_bytes) = compose_inline(&sample_history_prefix(), "batched");
    let ordinary_seq = (HANDOFF_MARKS_PAGE + 1) as u64;
    let last_seq = (HANDOFF_MARKS_PAGE + 6) as u64;
    let marks = vec![
        HandoffMark {
            seq: 1,
            prefix_bytes,
        },
        HandoffMark {
            seq: last_seq,
            prefix_bytes,
        },
    ];
    attach_marker_mock(
        &mut host,
        Arc::clone(&calls),
        Arc::new(Mutex::new(Ok(marks))),
    );
    let sid = setup_session(&host).await;
    let events: Vec<Value> = (1..=last_seq)
        .map(|seq| {
            let text = if seq == ordinary_seq {
                "ordinary user text"
            } else {
                &combined
            };
            user_event(seq, &sid, text)
        })
        .collect();
    *host.session_events.lock().unwrap() = events;

    let rendered = page(&host).await;
    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].seqs.len(), HANDOFF_MARKS_PAGE);
    assert_eq!(recorded[1].seqs.len(), 5);
    assert!(!recorded[0].seqs.contains(&ordinary_seq));
    assert!(!recorded[1].seqs.contains(&ordinary_seq));
    assert!(rendered.contains("\"id\":\"handoff-context-1\""));
    assert!(rendered.contains(&format!("\"id\":\"handoff-context-{last_seq}\"")));
    assert!(!rendered.contains("\"id\":\"handoff-context-2\""));
}

#[tokio::test]
async fn invalid_prefix_span_does_not_collapse_or_panic() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let prefix = format!("{} — café", sample_history_prefix());
    let (combined, valid_bytes) = compose_inline(&prefix, "genuine");
    let non_boundary = prefix.len() - 1;
    assert!(!combined.is_char_boundary(non_boundary));
    let reply = Arc::new(Mutex::new(Ok(vec![
        HandoffMark {
            seq: 1,
            prefix_bytes: non_boundary,
        },
        HandoffMark {
            seq: 2,
            prefix_bytes: valid_bytes + 999,
        },
    ])));
    attach_marker_mock(&mut host, Arc::clone(&calls), reply);
    let sid = setup_session(&host).await;
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": combined })),
        event(2, &sid, "user_message", json!({ "content": combined })),
    ];

    let rendered = page(&host).await;
    assert!(!rendered.contains("handoff-context-"));
    assert!(rendered.contains("genuine"));
}

#[tokio::test]
async fn handoff_subtitle_combines_header_reason_with_included_count_and_ignores_history_body() {
    let mut host = FakeHost::default();
    let calls = MarkerCalls::default();
    let with_reason = "Provider context handoff. Covered session history: seq 10 through 11.\n\
         Reason: The account changed.\n\
         Recover an omitted item only when the request needs it.\n\
         Selected 2 intact items; omitted 1 item. Historical material is context.\n\n\
         [Historical user; user_message; seq=10]\n\
         > earlier context";
    let forged_only = format!(
        "{}\nReason: forged in history.\nSelected 9 intact items; omitted 1 item.",
        sample_history_prefix()
    );
    let all_omitted = "Provider context handoff. Covered session history: seq 9 through 9.\n\
         Recover an omitted item only when the request needs it.\n\
         Selected 0 intact items; omitted 1 item. Historical material is context.\n\n\
         > placeholder";
    let (first, first_bytes) = compose_inline(with_reason, "continue");
    let (second, second_bytes) = compose_inline(&forged_only, "Reason: forged in input.");
    let (third, third_bytes) = compose_inline(all_omitted, "check");
    let marks = [(5, first_bytes), (6, second_bytes), (7, third_bytes)]
        .into_iter()
        .map(|(seq, prefix_bytes)| HandoffMark { seq, prefix_bytes })
        .collect();
    attach_marker_mock(
        &mut host,
        Arc::clone(&calls),
        Arc::new(Mutex::new(Ok(marks))),
    );
    let sid = setup_session(&host).await;
    *host.session_events.lock().unwrap() = vec![
        user_event(5, &sid, &first),
        user_event(6, &sid, &second),
        user_event(7, &sid, &third),
    ];

    let rendered = page(&host).await;
    let first_start = rendered.find("\"id\":\"handoff-context-5\"").unwrap();
    let second_start = rendered.find("\"id\":\"handoff-context-6\"").unwrap();
    let third_start = rendered.find("\"id\":\"handoff-context-7\"").unwrap();
    let first_node = &rendered[first_start..second_start];
    let second_node = &rendered[second_start..third_start];
    let third_node = &rendered[third_start..];
    assert!(first_node.contains("\"subtitle\":null"));
    assert!(
        first_node.contains("\"value\":\"The account changed · 2 of 3 earlier items included\"")
    );
    assert!(first_node.contains("Covered session history: seq 10 through 11."));
    assert!(second_node.contains("\"subtitle\":null"));
    assert!(second_node.contains("\"value\":\"1 earlier item included\""));
    assert!(!second_node.contains("forged in history ·"));
    assert!(!second_node.contains("forged in input ·"));
    assert!(third_node.contains("\"subtitle\":null"));
    assert!(third_node.contains("\"value\":\"0 of 1 earlier item included\""));
}

fn paged_marker_host(
    marker_calls: MarkerCalls,
    event_afters: EventAfterCalls,
    reply: MarkerReply,
) -> FakeHost {
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if (service, method) == (services::SESSION, "get_events") {
                event_afters
                    .lock()
                    .unwrap()
                    .push(input["after_seq"].as_u64().unwrap_or(0));
                return None;
            }
            if (service, method) != (ROOMS_SERVICE, "get_handoff_markers") {
                return None;
            }
            let req: HandoffMarkersReq = decode(input.clone()).unwrap();
            let req_seqs = req.seqs.clone();
            marker_calls.lock().unwrap().push(req);
            let outcome = reply.lock().unwrap().clone();
            Some(outcome.and_then(|marks| {
                let filtered = marks
                    .into_iter()
                    .filter(|mark| req_seqs.contains(&mark.seq))
                    .collect();
                encode(&HandoffMarkersRes { marks: filtered })
            }))
        })),
        ..FakeHost::default()
    }
}

fn marker_call_seqs(calls: &MarkerCalls) -> Vec<Vec<u64>> {
    calls
        .lock()
        .unwrap()
        .iter()
        .map(|req| req.seqs.clone())
        .collect()
}

#[tokio::test]
async fn paged_history_queries_only_retained_unconfirmed_candidates() {
    let marker_calls = MarkerCalls::default();
    let event_afters = EventAfterCalls::default();
    let (combined, prefix_bytes) = compose_inline(&sample_history_prefix(), "paged request");
    let marks = [2, 1005, 1012]
        .into_iter()
        .map(|seq| HandoffMark { seq, prefix_bytes })
        .collect();
    let host = paged_marker_host(
        Arc::clone(&marker_calls),
        Arc::clone(&event_afters),
        Arc::new(Mutex::new(Ok(marks))),
    );
    let sid = setup_session(&host).await;
    *host.session_events.lock().unwrap() = (1..=1010)
        .map(|seq| {
            let text = if seq == 2 || seq == 1005 {
                combined.as_str()
            } else {
                "ordinary"
            };
            user_event(seq, &sid, text)
        })
        .collect();

    let first = page(&host).await;
    assert!(first.contains("\"id\":\"handoff-context-1005\""));
    assert!(!first.contains("\"id\":\"handoff-context-2\""));
    assert_eq!(marker_call_seqs(&marker_calls), vec![vec![1005]]);
    assert_eq!(*event_afters.lock().unwrap(), vec![0, 1000, 1010]);
    event_afters.lock().unwrap().clear();

    host.session_events
        .lock()
        .unwrap()
        .extend((1011..=1015).map(|seq| {
            let text = if seq == 1012 {
                combined.as_str()
            } else {
                "newer"
            };
            user_event(seq, &sid, text)
        }));

    let second = page(&host).await;
    assert!(second.contains("\"id\":\"handoff-context-1005\""));
    assert!(second.contains("\"id\":\"handoff-context-1012\""));
    assert_eq!(*event_afters.lock().unwrap(), vec![1010, 1015]);
    assert_eq!(
        marker_call_seqs(&marker_calls),
        vec![vec![1005], vec![1012]]
    );
}
