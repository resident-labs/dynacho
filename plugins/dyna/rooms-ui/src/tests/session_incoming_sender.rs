use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dyna_room::handoff::{HandoffMark, HandoffMarkersReq, HandoffMarkersRes, compose_inline};
use dyna_room::input_provenance::{
    InputOrigin, InputProvenance, InputProvenanceReq, InputProvenanceRes, InputSpan,
};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::ui::{UiNode, UiSurface, UiTone};

use crate::chat::history::{self, SessionEventsCache};
use crate::ui_identity;

use super::session_chat::{event, page};
use super::*;

type ProvStream = Arc<Mutex<Vec<(u64, InputProvenance)>>>;

fn read_prov_stream(stream: &ProvStream, input: &Value) -> Result<Value, HostError> {
    let req: InputProvenanceReq = decode(input.clone()).unwrap();
    let guard = stream.lock().unwrap();
    let mut marks = Vec::new();
    let mut next_cursor = req.after_mark_seq;
    for (mark_seq, mark) in guard.iter() {
        if *mark_seq > req.after_mark_seq {
            marks.push(mark.clone());
            next_cursor = next_cursor.max(*mark_seq);
        }
    }
    encode(&InputProvenanceRes { marks, next_cursor })
}

fn host_with_provenance(stream: ProvStream) -> FakeHost {
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
            (service == ROOMS_SERVICE && method == "get_input_provenance")
                .then(|| read_prov_stream(&stream, input))
        })),
        ..FakeHost::default()
    }
}

fn host_with_handoff_and_provenance(
    stream: ProvStream,
    expose_handoff: Arc<AtomicBool>,
    prefix_bytes: usize,
) -> FakeHost {
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service != ROOMS_SERVICE {
                return None;
            }
            if method == "get_handoff_markers" {
                let req: HandoffMarkersReq = decode(input.clone()).unwrap();
                let marks = if expose_handoff.load(Ordering::SeqCst) && req.seqs.contains(&1) {
                    vec![HandoffMark {
                        seq: 1,
                        prefix_bytes,
                    }]
                } else {
                    Vec::new()
                };
                return Some(encode(&HandoffMarkersRes { marks }));
            }
            (method == "get_input_provenance").then(|| read_prov_stream(&stream, input))
        })),
        ..FakeHost::default()
    }
}

fn find_collapsible<'a>(node: &'a UiNode, target_id: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::Collapsible { id, .. } if id == target_id => Some(node),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Collapsible { children, .. } => children
            .iter()
            .find_map(|child| find_collapsible(child, target_id)),
        _ => None,
    }
}

fn find_rich_text<'a>(node: &'a UiNode, value: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::RichText { value: v, .. } if v == value => Some(node),
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Collapsible { children, .. } => {
            children.iter().find_map(|child| find_rich_text(child, value))
        }
        _ => None,
    }
}

fn single_span_mark(
    seq: u64,
    content: &str,
    body: &str,
    origin: InputOrigin,
    surface: Surface,
) -> InputProvenance {
    let body_start = content.find(body).unwrap();
    InputProvenance {
        seq,
        prompt_bytes: content.len(),
        spans: vec![InputSpan {
            body_start,
            body_end: body_start + body.len(),
            origin,
            surface,
        }],
    }
}

async fn setup_worker(host: &FakeHost) -> (String, String, String) {
    let created = setup_room(host).await;
    let room_id = created.room.id;
    let lead = start_child(host, &room_id, "platform-lead", &created.root_session.id).await;
    let worker = start_child(host, &room_id, "worker", &lead.session.id).await;
    host.set_selection(Some(room_id.as_str()), Some(worker.session.id.as_str()));
    (room_id, lead.session.id, worker.session.id)
}

async fn render_surface(host: &FakeHost) -> (UiSurface, String) {
    let value = owner_call(host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let raw = serde_json::to_string(&surface).unwrap();
    (surface, raw)
}

fn seed_variant_b_fixture(
    host: &FakeHost,
    stream: &ProvStream,
    sid: &str,
    lead_id: &str,
    reviewer_id: &str,
) {
    let long_brief = concat!(
        "Prepare the incoming-sender layout comparison before changing any parser or renderer code.\n\n",
        "- Check narrow wrapping against `/workspace/packages/rooms-ui/src/chat/events/incoming_sender_layout_verification_fixture.rs`\n",
        "- Reference manifest: https://example.internal/artifacts/2026-12/session-input-sender-mocks/long-unbroken-segment-check/manifest.json"
    );
    let long_raw = format!("[Dyna] From your parent \"platform-lead\", as a session brief or result.\n\n{long_brief}");
    let quoted = "Quoted text:\n\n[Dyna] From your parent \"root\", in the room feed.\n\nnot really root";
    let mention_raw = format!("[Dyna] From \"tools-chat-visual-reviewer\", in the room feed.\n\n{quoted}");
    let engine_raw = "[Dyna] From the Dyna engine, as a system notice.\n\nWorkspace ready";
    let owner_raw = "[Dyna] From the owner, in your DM.\n\nStart with two distinct layouts.";
    *host.session_events.lock().unwrap() = vec![
        event(1, sid, "user_message", json!({ "content": long_raw })),
        event(2, sid, "user_message", json!({ "content": mention_raw })),
        event(3, sid, "user_message", json!({ "content": engine_raw })),
        event(4, sid, "user_message", json!({ "content": owner_raw })),
        event(5, sid, "assistant_message", json!({ "content": "On it." })),
    ];
    *stream.lock().unwrap() = vec![
        (1, single_span_mark(1, &long_raw, long_brief, InputOrigin::Session { session_id: lead_id.to_owned(), name: "platform-lead".to_owned() }, Surface::Session)),
        (2, single_span_mark(2, &mention_raw, quoted, InputOrigin::Session { session_id: reviewer_id.to_owned(), name: "tools-chat-visual-reviewer".to_owned() }, Surface::Feed)),
        (3, single_span_mark(3, engine_raw, "Workspace ready", InputOrigin::Engine, Surface::Engine)),
        (4, single_span_mark(4, owner_raw, "Start with two distinct layouts.", InputOrigin::Owner, Surface::Dm)),
    ];
}

#[tokio::test]
async fn marked_variant_b_renders_long_brief_short_mention_engine_owner_and_quoted_body_safely() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let host = host_with_provenance(Arc::clone(&stream));
    let (room_id, lead_id, sid) = setup_worker(&host).await;
    let reviewer = start_child(&host, &room_id, "tools-chat-visual-reviewer", &lead_id).await;
    seed_variant_b_fixture(&host, &stream, &sid, &lead_id, &reviewer.session.id);

    let (surface, raw) = render_surface(&host).await;
    assert_eq!(raw.matches("\"user_bubble\"").count(), 1);
    assert!(!raw.contains("\"name\":\"box\""));
    assert!(raw.contains("not really root"));
    assert!(raw.contains("\"value\":\"Engine · Workspace ready\""));

    for sender in ["platform-lead", "tools-chat-visual-reviewer"] {
        let UiNode::RichText { tone, bold, color, .. } =
            find_rich_text(&surface.root, sender).unwrap()
        else {
            unreachable!();
        };
        assert_eq!((*tone, *bold, color), (UiTone::Default, true, &None));
        assert!(raw.contains(&ui_identity::color(sender)));
    }

    let UiNode::Collapsible { title, trailing, default_open, children, .. } =
        find_collapsible(&surface.root, &format!("session-input-{sid}-1")).unwrap()
    else {
        unreachable!();
    };
    assert!(title.starts_with("Prepare the incoming-sender layout comparison"));
    assert_eq!((trailing.as_deref(), *default_open), (Some("4 lines"), false));
    let expanded = serde_json::to_string(children).unwrap();
    assert!(expanded.contains("incoming_sender_layout_verification_fixture.rs"));
    assert!(expanded.contains("long-unbroken-segment-check/manifest.json"));
}

#[tokio::test]
async fn root_face_uses_real_session_id_and_attachment_suffix_is_preserved() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let host = host_with_provenance(Arc::clone(&stream));
    let created = setup_room(&host).await;
    let lead = start_child(&host, &created.room.id, "lead", &created.root_session.id).await;
    let sid = &lead.session.id;
    host.set_selection(Some(created.room.id.as_str()), Some(sid.as_str()));

    let root_prompt = "[Dyna] From your parent \"root\", in the room feed.\n\nfrom root";
    let root_with_att = format!("{root_prompt}\n\n[Attachments: plan.md]");
    let sibling_raw = "[Dyna] From your sibling ops:release-lead, in the room feed.\n\ncross-room";
    let unmarked_raw = "[Dyna] From \"retired\", in the room feed.\n\nunmarked history";
    *host.session_events.lock().unwrap() = vec![
        event(1, sid, "user_message", json!({ "content": root_with_att })),
        event(2, sid, "user_message", json!({ "content": sibling_raw })),
        event(3, sid, "user_message", json!({ "content": unmarked_raw })),
    ];
    *stream.lock().unwrap() = vec![
        (1, InputProvenance {
            seq: 1,
            prompt_bytes: root_prompt.len(),
            spans: vec![InputSpan {
                body_start: root_prompt.len() - "from root".len(),
                body_end: root_prompt.len(),
                origin: InputOrigin::Session { session_id: created.root_session.id.clone(), name: "old-root".to_owned() },
                surface: Surface::Feed,
            }],
        }),
        (2, single_span_mark(2, sibling_raw, "cross-room", InputOrigin::Sibling { room: "ops".to_owned(), session_name: "release-lead".to_owned() }, Surface::Feed)),
    ];

    let (surface, raw) = render_surface(&host).await;
    assert_eq!(raw.matches("\"name\":\"box\"").count(), 1);
    assert!(find_rich_text(&surface.root, "root").is_some());
    assert!(raw.contains("[Attachments: plan.md]"));
    assert!(find_rich_text(&surface.root, "ops:release-lead").is_some());
    assert_eq!(raw.matches("\"user_bubble\"").count(), 1);
    assert!(raw.contains("unmarked history") && find_rich_text(&surface.root, "retired").is_none());
}

#[tokio::test]
async fn after_slice_mark_upgrades_initial_input_even_after_later_native_steer_with_no_transcript_advance() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let host = host_with_provenance(Arc::clone(&stream));
    let (_, lead_id, sid) = setup_worker(&host).await;

    let initial_raw = "[Dyna] From your parent \"platform-lead\", in the room feed.\n\ninitial task";
    let steer_raw = "[Dyna] From \"helper\", in the room feed.\n\nmid-turn native steer";
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": initial_raw })),
        event(2, &sid, "user_message", json!({ "content": steer_raw })),
    ];
    assert_eq!(page(&host).await.matches("\"user_bubble\"").count(), 2);

    stream.lock().unwrap().push((
        1,
        single_span_mark(
            1,
            initial_raw,
            "initial task",
            InputOrigin::Session { session_id: lead_id, name: "platform-lead".to_owned() },
            Surface::Feed,
        ),
    ));
    let after = page(&host).await;
    assert_eq!(after.matches("\"user_bubble\"").count(), 1);
    assert!(after.contains("\"value\":\"platform-lead\"") && after.contains("mid-turn native steer"));
}

#[tokio::test]
async fn overlapping_refresh_retains_marks_not_yet_present_in_event_view() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let host = host_with_provenance(Arc::clone(&stream));
    let (_, lead_id, sid) = setup_worker(&host).await;

    let seq2_raw = "[Dyna] From your parent \"platform-lead\", in the room feed.\n\narriving next";
    *host.session_events.lock().unwrap() =
        vec![event(1, &sid, "assistant_message", json!({ "content": "earlier" }))];
    stream.lock().unwrap().push((
        1,
        single_span_mark(
            2,
            seq2_raw,
            "arriving next",
            InputOrigin::Session { session_id: lead_id, name: "platform-lead".to_owned() },
            Surface::Feed,
        ),
    ));
    assert!(page(&host).await.contains("earlier"));

    host.session_events
        .lock()
        .unwrap()
        .push(event(2, &sid, "user_message", json!({ "content": seq2_raw })));
    let second = page(&host).await;
    assert_eq!(second.matches("\"user_bubble\"").count(), 0);
    assert!(second.contains("\"value\":\"platform-lead\"") && second.contains("arriving next"));
}

#[tokio::test]
async fn mounted_dyna_rooms_service_round_trip_serves_input_provenance_marks() {
    let host = FakeHost::default();
    let (_, lead_id, sid) = setup_worker(&host).await;
    let raw = "[Dyna] From your parent \"platform-lead\", in the room feed.\n\nmounted round trip";
    let mark = single_span_mark(
        1,
        raw,
        "mounted round trip",
        InputOrigin::Session { session_id: lead_id, name: "platform-lead".to_owned() },
        Surface::Feed,
    );
    let _ = host
        .kernel_call(
            services::STORAGE,
            "log_append",
            json!({
                "stream": format!("dyna.session.{sid}.input_prov"),
                "data": serde_json::to_value(&mark).unwrap(),
            }),
        )
        .await
        .unwrap();
    *host.session_events.lock().unwrap() =
        vec![event(1, &sid, "user_message", json!({ "content": raw }))];

    let rendered = page(&host).await;
    assert_eq!(rendered.matches("\"user_bubble\"").count(), 0);
    assert!(rendered.contains("\"value\":\"platform-lead\"") && rendered.contains("mounted round trip"));
}

#[tokio::test]
async fn missing_handoff_marker_falls_back_to_unmarked_then_upgrades_with_marker() {
    let prefix = "Provider context handoff. Covered session history: seq 1 through 2.\n\
                  Reason: account switch.\n\
                  Selected 1 intact item; omitted 0 items. Historical material is context.";
    let body = "task after switch";
    let framed = format!("[Dyna] From your parent \"platform-lead\", in the room feed.\n\n{body}");
    let (combined, prefix_bytes) = compose_inline(prefix, &framed);
    let expose_handoff = Arc::new(AtomicBool::new(false));
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let host = host_with_handoff_and_provenance(
        Arc::clone(&stream),
        Arc::clone(&expose_handoff),
        prefix_bytes,
    );
    let (_, lead_id, sid) = setup_worker(&host).await;

    *host.session_events.lock().unwrap() =
        vec![event(1, &sid, "user_message", json!({ "content": combined }))];
    stream.lock().unwrap().push((
        1,
        InputProvenance {
            seq: 1,
            prompt_bytes: combined.len(),
            spans: vec![InputSpan {
                body_start: combined.len() - body.len(),
                body_end: combined.len(),
                origin: InputOrigin::Session { session_id: lead_id, name: "platform-lead".to_owned() },
                surface: Surface::Feed,
            }],
        },
    ));

    let without = page(&host).await;
    assert!(without.contains("Provider context handoff.") && without.contains("user_bubble"));
    assert!(!without.contains("\"id\":\"handoff-context-1\""));

    expose_handoff.store(true, Ordering::SeqCst);
    let with_mark = page(&host).await;
    assert!(with_mark.contains("\"id\":\"handoff-context-1\""));
    assert!(with_mark.contains("\"value\":\"platform-lead\"") && with_mark.contains(body));
    assert!(!with_mark.contains("user_bubble"));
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

fn empty_span(offset: usize, origin: InputOrigin, surface: Surface) -> InputSpan {
    InputSpan {
        body_start: offset,
        body_end: offset,
        origin,
        surface,
    }
}

#[tokio::test]
async fn header_only_engine_and_empty_batch_spans_omit_empty_headers_while_single_image_keeps_sender() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let host = host_with_provenance(Arc::clone(&stream));
    let (_, lead_id, sid) = setup_worker(&host).await;
    let lead_origin = InputOrigin::Session { session_id: lead_id, name: "platform-lead".to_owned() };

    let engine_only = "[Dyna] From the Dyna engine, as a system notice.";
    let batch_prompt = "[Dyna] From \"platform-lead\", in the room feed.\n\n[Dyna] From the owner, in your DM.";
    let batch_raw = format!("{batch_prompt}\n\n[Attachments: spec.md]");
    let single_img_raw = "[Dyna] From \"platform-lead\", in the room feed.";
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": engine_only })),
        event(2, &sid, "user_message", json!({ "content": batch_raw, "images": [sample_image()] })),
        event(3, &sid, "user_message", json!({ "content": single_img_raw, "images": [sample_image()] })),
    ];
    *stream.lock().unwrap() = vec![
        (1, InputProvenance { seq: 1, prompt_bytes: engine_only.len(), spans: vec![empty_span(engine_only.len(), InputOrigin::Engine, Surface::Engine)] }),
        (2, InputProvenance { seq: 2, prompt_bytes: batch_prompt.len(), spans: vec![empty_span(46, lead_origin.clone(), Surface::Feed), empty_span(batch_prompt.len(), InputOrigin::Owner, Surface::Dm)] }),
        (3, InputProvenance { seq: 3, prompt_bytes: single_img_raw.len(), spans: vec![empty_span(single_img_raw.len(), lead_origin, Surface::Feed)] }),
    ];

    let raw = page(&host).await;
    assert!(!raw.contains("Engine notice"));
    assert!(raw.contains("\"id\":\"user-imgs-2-images\"") && raw.contains("[Attachments: spec.md]"));
    assert_eq!(raw.matches("\"value\":\"platform-lead\"").count(), 1);
    assert!(raw.contains("\"id\":\"incoming-imgs-3\""));
    assert_eq!(raw.matches("\"user_bubble\"").count(), 1);
}

#[tokio::test]
async fn single_engine_notice_keeps_attachment_suffix_without_owner_bubble() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let host = host_with_provenance(Arc::clone(&stream));
    let (_, _, sid) = setup_worker(&host).await;

    let with_text = "[Dyna] From the Dyna engine, as a system notice.\n\nJob j1 finished";
    let with_text_raw = format!("{with_text}\n\n[Attachments: log.txt]");
    let header_only = "[Dyna] From the Dyna engine, as a system notice.";
    let header_only_raw = format!("{header_only}\n\n[Attachments: report.md]");
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": with_text_raw, "images": [sample_image()] })),
        event(2, &sid, "user_message", json!({ "content": header_only_raw })),
    ];
    *stream.lock().unwrap() = vec![
        (1, InputProvenance {
            seq: 1,
            prompt_bytes: with_text.len(),
            spans: vec![InputSpan {
                body_start: with_text.len() - "Job j1 finished".len(),
                body_end: with_text.len(),
                origin: InputOrigin::Engine,
                surface: Surface::Engine,
            }],
        }),
        (2, InputProvenance {
            seq: 2,
            prompt_bytes: header_only.len(),
            spans: vec![empty_span(header_only.len(), InputOrigin::Engine, Surface::Engine)],
        }),
    ];

    let raw = page(&host).await;
    assert_eq!(raw.matches("[Attachments: log.txt]").count(), 1);
    assert_eq!(raw.matches("[Attachments: report.md]").count(), 1);
    assert!(raw.contains("\"title\":\"Engine · Job j1 finished\""));
    assert!(raw.contains("\"value\":\"Engine · [Attachments: report.md]\""));
    assert!(raw.contains("\"id\":\"user-imgs-1-images\""));
    assert_eq!(raw.matches("\"user_bubble\"").count(), 1);
}

type ProvCalls = Arc<Mutex<Vec<u64>>>;

fn read_prov_page(
    stream: &ProvStream,
    calls: &ProvCalls,
    input: &Value,
    page_size: usize,
) -> Result<Value, HostError> {
    let req: InputProvenanceReq = decode(input.clone()).unwrap();
    calls.lock().unwrap().push(req.after_mark_seq);
    let limit = req.limit.map_or(page_size, |l| l.min(page_size));
    let guard = stream.lock().unwrap();
    let mut marks = Vec::new();
    let mut next_cursor = req.after_mark_seq;
    for (mark_seq, mark) in guard.iter() {
        if *mark_seq <= req.after_mark_seq {
            continue;
        }
        marks.push(mark.clone());
        next_cursor = next_cursor.max(*mark_seq);
        if marks.len() >= limit {
            break;
        }
    }
    encode(&InputProvenanceRes { marks, next_cursor })
}

fn paged_provenance_host(stream: ProvStream, page_size: usize) -> (FakeHost, ProvCalls) {
    let calls: ProvCalls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let host = FakeHost {
        services: Some(Box::new(move |service, method, input| {
            (service == ROOMS_SERVICE && method == "get_input_provenance")
                .then(|| read_prov_page(&stream, &recorded, input, page_size))
        })),
        ..FakeHost::default()
    };
    (host, calls)
}

fn take_prov_calls(calls: &ProvCalls) -> Vec<u64> {
    std::mem::take(&mut *calls.lock().unwrap())
}

fn lead_framed(body: &str) -> String {
    format!("[Dyna] From your parent \"platform-lead\", in the room feed.\n\n{body}")
}

fn lead_mark(seq: u64, raw: &str, body: &str, lead_id: &str) -> InputProvenance {
    single_span_mark(
        seq,
        raw,
        body,
        InputOrigin::Session {
            session_id: lead_id.to_owned(),
            name: "platform-lead".to_owned(),
        },
        Surface::Feed,
    )
}

fn long_session_events(sid: &str, total: u64, overrides: &[(u64, String)]) -> Vec<Value> {
    (1..=total)
        .map(|seq| {
            if let Some((_, content)) = overrides.iter().find(|(s, _)| *s == seq) {
                event(seq, sid, "user_message", json!({ "content": content }))
            } else {
                event(seq, sid, "assistant_message", json!({ "content": format!("reply-{seq:04}") }))
            }
        })
        .collect()
}

#[tokio::test]
async fn cold_load_discards_older_provenance_pages_while_advancing_cursor_and_keeping_future_marks() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let (host, prov_calls) = paged_provenance_host(Arc::clone(&stream), 2);
    let (_, lead_id, sid) = setup_worker(&host).await;

    let raw_old = lead_framed("evicted-input");
    let raw_201 = lead_framed("first-retained-input");
    let raw_1200 = lead_framed("tail-retained-input");
    let raw_1201 = lead_framed("concurrent-future-input");
    *host.session_events.lock().unwrap() =
        long_session_events(&sid, 1200, &[(201, raw_201.clone()), (1200, raw_1200.clone())]);
    *stream.lock().unwrap() = vec![
        (1, lead_mark(1, &raw_old, "evicted-input", &lead_id)),
        (2, lead_mark(200, &raw_old, "evicted-input", &lead_id)),
        (3, lead_mark(150, &raw_old, "evicted-input", &lead_id)),
        (4, lead_mark(201, &raw_201, "first-retained-input", &lead_id)),
        (5, lead_mark(1200, &raw_1200, "tail-retained-input", &lead_id)),
        (6, lead_mark(1201, &raw_1201, "concurrent-future-input", &lead_id)),
    ];

    let cache = SessionEventsCache::default();
    let loaded = history::load(&cache, &host, &sid).await;
    assert_eq!(loaded.loaded_provenance_seqs(), vec![201, 1200, 1201]);
    assert_eq!(loaded.loaded_prov_cursor(), 6);
    assert_eq!(take_prov_calls(&prov_calls), vec![0, 2, 4, 6]);

    let first = page(&host).await;
    assert_eq!(take_prov_calls(&prov_calls), vec![0, 2, 4, 6]);
    assert_eq!(first.matches("\"user_bubble\"").count(), 0);
    assert_eq!(first.matches("\"value\":\"platform-lead\"").count(), 2);
    assert!(first.contains("first-retained-input") && first.contains("tail-retained-input"));

    let warm = page(&host).await;
    assert_eq!(take_prov_calls(&prov_calls), vec![6]);
    assert_eq!(warm.matches("\"value\":\"platform-lead\"").count(), 2);

    host.session_events
        .lock()
        .unwrap()
        .push(event(1201, &sid, "user_message", json!({ "content": raw_1201 })));
    let after_append = page(&host).await;
    assert_eq!(take_prov_calls(&prov_calls), vec![6]);
    assert_eq!(after_append.matches("\"user_bubble\"").count(), 0);
    assert_eq!(after_append.matches("\"value\":\"platform-lead\"").count(), 2);
    assert!(!after_append.contains("first-retained-input"));
    assert!(after_append.contains("tail-retained-input") && after_append.contains("concurrent-future-input"));
}

#[tokio::test]
async fn late_mark_for_retained_row_after_higher_seq_and_older_page_is_not_stopped_early() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let (host, prov_calls) = paged_provenance_host(Arc::clone(&stream), 2);
    let (_, lead_id, sid) = setup_worker(&host).await;

    let raw_old = lead_framed("evicted-row");
    let raw_205 = lead_framed("retained-late-cold");
    let raw_210 = lead_framed("retained-late-warm");
    let raw_1200 = lead_framed("retained-tail-row");
    *host.session_events.lock().unwrap() = long_session_events(
        &sid,
        1200,
        &[
            (205, raw_205.clone()),
            (210, raw_210.clone()),
            (1200, raw_1200.clone()),
        ],
    );
    *stream.lock().unwrap() = vec![
        (1, lead_mark(10, &raw_old, "evicted-row", &lead_id)),
        (2, lead_mark(1200, &raw_1200, "retained-tail-row", &lead_id)),
        (3, lead_mark(50, &raw_old, "evicted-row", &lead_id)),
        (4, lead_mark(205, &raw_205, "retained-late-cold", &lead_id)),
    ];

    let first = page(&host).await;
    assert_eq!(take_prov_calls(&prov_calls), vec![0, 2, 4]);
    assert_eq!(first.matches("\"value\":\"platform-lead\"").count(), 2);
    assert_eq!(first.matches("\"user_bubble\"").count(), 1);
    assert!(first.contains("retained-late-cold") && first.contains("retained-tail-row"));

    stream.lock().unwrap().extend([
        (5, lead_mark(20, &raw_old, "evicted-row", &lead_id)),
        (6, lead_mark(210, &raw_210, "retained-late-warm", &lead_id)),
    ]);
    let second = page(&host).await;
    assert_eq!(take_prov_calls(&prov_calls), vec![4, 6]);
    assert_eq!(second.matches("\"value\":\"platform-lead\"").count(), 3);
    assert_eq!(second.matches("\"user_bubble\"").count(), 0);
    assert!(second.contains("retained-late-warm"));
}

#[tokio::test]
async fn empty_session_cold_load_retains_future_mark_until_first_event_arrives() {
    let stream: ProvStream = Arc::new(Mutex::new(Vec::new()));
    let (host, prov_calls) = paged_provenance_host(Arc::clone(&stream), 2);
    let (_, lead_id, sid) = setup_worker(&host).await;

    let raw_1 = lead_framed("first-concurrent-input");
    stream
        .lock()
        .unwrap()
        .push((1, lead_mark(1, &raw_1, "first-concurrent-input", &lead_id)));

    let cache = SessionEventsCache::default();
    let loaded = history::load(&cache, &host, &sid).await;
    assert_eq!(loaded.loaded_provenance_seqs(), vec![1]);
    assert_eq!(loaded.loaded_prov_cursor(), 1);
    assert_eq!(take_prov_calls(&prov_calls), vec![0, 1]);

    let empty = page(&host).await;
    assert_eq!(take_prov_calls(&prov_calls), vec![0, 1]);
    assert!(empty.contains("No messages yet"));

    host.session_events
        .lock()
        .unwrap()
        .push(event(1, &sid, "user_message", json!({ "content": raw_1 })));
    let arrived = page(&host).await;
    assert_eq!(take_prov_calls(&prov_calls), vec![1]);
    assert_eq!(arrived.matches("\"user_bubble\"").count(), 0);
    assert_eq!(arrived.matches("\"value\":\"platform-lead\"").count(), 1);
    assert!(arrived.contains("first-concurrent-input"));
}
