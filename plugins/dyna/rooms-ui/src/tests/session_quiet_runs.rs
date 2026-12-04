use dyna_room::api::RoomTree;
use dyna_room::handoff::{HandoffMark, HandoffMarkersReq, HandoffMarkersRes, compose_inline};
use dyna_room::render::{InputFrame, frame_principal, frame_reply, render_input, surface_label};
use dyna_room::types::{Conversation, PostCreated, ReplyChannel, ReplyKind};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::ui::{UiNode, UiSurface, UiTone};

use super::session_chat::event;
use super::*;

fn framed_input(from: Principal, surface: Surface, reply: ReplyChannel, text: &str) -> String {
    let tree = RoomTree::default();
    let frame = InputFrame {
        sender: frame_principal(&tree, "lead", &from),
        surface: surface_label(surface).to_owned(),
        reroute: None,
        reply: frame_reply(&tree, "lead", &reply),
    };
    let post = PostCreated {
        text: text.to_owned(),
        home: Conversation::Feed,
        mentions: Vec::new(),
        context: String::new(),
        spoken: false,
        source: None,
        hook: String::new(),
        attachments: Vec::new(),
    };
    render_input(&frame, &post)
}

fn engine_frame(text: &str) -> String {
    framed_input(
        Principal::Engine,
        Surface::Engine,
        ReplyChannel::none(),
        text,
    )
}

fn owner_dm_frame(text: &str) -> String {
    let reply = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(Principal::Owner),
        home: Conversation::Dm {
            session: "lead".to_owned(),
        },
        reply_to: String::new(),
    };
    framed_input(Principal::Owner, Surface::Dm, reply, text)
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

fn named_call(seq: u64, sid: &str, call_id: &str, name: &str) -> Value {
    event(
        seq,
        sid,
        "tool_call",
        json!({
            "call_id": call_id,
            "name": name,
            "arguments": { "command": "true" }
        }),
    )
}

fn cmd_call(seq: u64, sid: &str, call_id: &str, desc: &str) -> Value {
    event(
        seq,
        sid,
        "tool_call",
        json!({
            "call_id": call_id,
            "name": "run_command",
            "arguments": { "description": desc, "command": "true" }
        }),
    )
}

fn cmd_result(seq: u64, sid: &str, call_id: &str, ok: bool, mcp_span: Option<(u64, u64)>) -> Value {
    let mut payload = json!({
        "call_id": call_id,
        "ok": ok,
        "result": { "ok": ok, "output": if ok { "ok" } else { "boom" } }
    });
    if let Some((start, end)) = mcp_span
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("mcp_started_at_ms".to_owned(), json!(start));
        obj.insert("mcp_finished_at_ms".to_owned(), json!(end));
    }
    event(seq, sid, "tool_result", payload)
}

fn post_call(seq: u64, sid: &str, call_id: &str, name: &str, text: &str) -> Value {
    event(
        seq,
        sid,
        "tool_call",
        json!({
            "call_id": call_id,
            "name": name,
            "arguments": { "text": text, "mentions": [] }
        }),
    )
}

async fn render_session(host: &FakeHost) -> (UiSurface, String) {
    let value = owner_call(host, "render_ui", json!({ "slot": "dyna_rooms_session" }))
        .await
        .unwrap();
    let surface: UiSurface = decode(value).unwrap();
    let raw = serde_json::to_string(&surface).unwrap();
    (surface, raw)
}

async fn setup_lead(host: &FakeHost) -> (String, String) {
    let created = setup_room(host).await;
    let room_id = created.room.id;
    let lead = start_child(host, &room_id, "lead", &created.root_session.id).await;
    let sid = lead.session.id;
    host.set_selection(Some(room_id.as_str()), Some(sid.as_str()));
    (room_id, sid)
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

fn contains_id(node: &UiNode, target_id: &str) -> bool {
    match node {
        UiNode::Collapsible { id, children, .. } => {
            id == target_id || children.iter().any(|child| contains_id(child, target_id))
        }
        UiNode::Markdown { id, .. }
        | UiNode::ImageGallery { id, .. }
        | UiNode::SelectableText { id, .. } => id == target_id,
        UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Scroll { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Card { children, .. }
        | UiNode::Clickable { children, .. } => {
            children.iter().any(|child| contains_id(child, target_id))
        }
        _ => false,
    }
}

fn stream_children(surface: &UiSurface) -> &[UiNode] {
    fn find_scroll(node: &UiNode) -> Option<&[UiNode]> {
        match node {
            UiNode::Scroll { children, .. } => {
                let Some(UiNode::Box {
                    children: centered, ..
                }) = children.first()
                else {
                    return None;
                };
                Some(centered.as_slice())
            }
            UiNode::Box { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Column { children, .. }
            | UiNode::Overlay { children, .. }
            | UiNode::Card { children, .. }
            | UiNode::Clickable { children, .. }
            | UiNode::Collapsible { children, .. } => children.iter().find_map(find_scroll),
            _ => None,
        }
    }
    find_scroll(&surface.root).expect("expected session scroll container")
}

#[tokio::test]
async fn cross_kind_no_tool_run_keeps_two_inline_and_folds_three_muted() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let notice = engine_frame("Job j1 finished\nstdout");
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": notice })),
        event(2, &sid, "activity", json!({ "text": "Waiting on checks" })),
    ];

    let (two_surface, two_raw) = render_session(&host).await;
    assert!(find_collapsible(&two_surface.root, &format!("session-events-{sid}-1")).is_none());
    let UiNode::Collapsible { tone, .. } =
        find_collapsible(&two_surface.root, &format!("session-notice-{sid}-1-0")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(*tone, UiTone::Muted);
    assert!(two_raw.contains("Waiting on checks"));

    host.session_events.lock().unwrap().push(event(
        3,
        &sid,
        "context_message",
        json!({ "content": "Contacts: you=lead" }),
    ));
    let (three_surface, _) = render_session(&host).await;
    let UiNode::Collapsible {
        title,
        trailing,
        icon,
        tone,
        default_open,
        children,
        ..
    } = find_collapsible(&three_surface.root, &format!("session-events-{sid}-1")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "3 events · Context update · Contacts: you=lead");
    assert_eq!(trailing, &None);
    assert_eq!(icon.as_deref(), Some("info"));
    assert_eq!(*tone, UiTone::Muted);
    assert!(!default_open);
    assert_eq!(children.len(), 3);
    assert!(contains_id(
        &children[0],
        &format!("session-notice-{sid}-1-0")
    ));
    let UiNode::Collapsible { tone: ctx_tone, .. } = &children[2] else {
        panic!("expected muted context collapsible");
    };
    assert_eq!(*ctx_tone, UiTone::Muted);
}

#[tokio::test]
async fn tool_work_run_computes_interleaved_span_and_surfaces_earlier_failure() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "run checks" })),
        cmd_call(2, &sid, "c1", "lint"),
        cmd_result(3, &sid, "c1", false, Some((2_000, 5_000))),
        cmd_call(4, &sid, "c2", "test"),
        cmd_result(5, &sid, "c2", true, Some((1_000, 8_100))),
        cmd_call(6, &sid, "c3", "verify"),
        cmd_result(7, &sid, "c3", true, Some((3_000, 6_000))),
        event(8, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (surface, _) = render_session(&host).await;
    let UiNode::Collapsible {
        title,
        trailing,
        icon,
        tone,
        default_open,
        children,
        ..
    } = find_collapsible(&surface.root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "3 tool calls · 7.1s");
    assert_eq!(trailing.as_deref(), Some("1 failed"));
    assert_eq!(icon, &None);
    assert_eq!(*tone, UiTone::Muted);
    assert!(!default_open);
    assert_eq!(children.len(), 3);
    assert!(contains_id(&children[0], "tool-c1"));
    assert!(contains_id(&children[1], "tool-c2"));
    assert!(contains_id(&children[2], "tool-c3"));
}

#[tokio::test]
async fn tool_work_run_omits_incomplete_timestamps_and_preserves_nested_exit_code_failure() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let exit_fail = event(
        4,
        &sid,
        "tool_result",
        json!({
            "call_id": "c1",
            "ok": true,
            "mcp_started_at_ms": 1_000,
            "result": { "exit_code": 1, "output": "failed" }
        }),
    );
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "run" })),
        event(2, &sid, "activity", json!({ "text": "Starting check" })),
        cmd_call(3, &sid, "c1", "check"),
        exit_fail,
        event(5, &sid, "assistant_message", json!({ "content": "failed" })),
    ];

    let (surface, _) = render_session(&host).await;
    let UiNode::Collapsible {
        title,
        trailing,
        icon,
        tone,
        children,
        ..
    } = find_collapsible(&surface.root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "1 tool call");
    assert_eq!(trailing.as_deref(), Some("1 failed"));
    assert_eq!(icon, &None);
    assert_eq!(*tone, UiTone::Muted);
    assert_eq!(children.len(), 2);
    assert!(contains_id(&children[1], "tool-c1"));
}

#[tokio::test]
async fn sandbox_qualified_post_splits_work_runs_while_non_post_suffix_folds() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "start" })),
        cmd_call(2, &sid, "c1", "solo"),
        cmd_result(3, &sid, "c1", true, None),
        post_call(4, &sid, "p1", "mcp__sandbox__post", "Posted update"),
        named_call(5, &sid, "c2", "http_post"),
        cmd_result(6, &sid, "c2", true, None),
        cmd_call(7, &sid, "c3", "after"),
        cmd_result(8, &sid, "c3", true, None),
        event(9, &sid, "assistant_message", json!({ "content": "done" })),
    ];

    let (surface, _) = render_session(&host).await;
    let top = stream_children(&surface);
    let UiNode::Box { children, .. } = &top[1] else {
        panic!("expected assistant turn box");
    };
    assert_eq!(children.len(), 4);
    assert!(find_collapsible(&children[0], &format!("session-events-{sid}-2")).is_none());
    assert!(contains_id(&children[0], "tool-c1"));
    assert!(contains_id(&children[1], "sent-post-4"));
    let UiNode::Collapsible {
        title,
        children: folded,
        ..
    } = find_collapsible(&children[2], &format!("session-events-{sid}-5")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "2 tool calls");
    assert!(contains_id(&folded[0], "tool-c2"));
    assert!(contains_id(&folded[1], "tool-c3"));
    assert!(contains_id(&children[3], "assistant-9"));
}

fn handoff_marker_host(seq: u64, prefix_bytes: usize) -> FakeHost {
    FakeHost {
        services: Some(Box::new(move |service, method, input| {
            if service != ROOMS_SERVICE || method != "get_handoff_markers" {
                return None;
            }
            let req: HandoffMarkersReq = decode(input.clone()).unwrap();
            let marks = req
                .seqs
                .contains(&seq)
                .then_some(HandoffMark { seq, prefix_bytes })
                .into_iter()
                .collect();
            Some(encode(&HandoffMarkersRes { marks }))
        })),
        ..FakeHost::default()
    }
}

#[tokio::test]
async fn raw_user_message_compacted_and_handoff_act_as_hard_boundaries() {
    let prefix = "Provider context handoff. Covered session history: seq 1 through 1.\n\
                  Reason: account switch.\n\
                  Selected 1 intact item; omitted 0 items. Historical material is context.";
    let notices = [
        engine_frame("Notice A"),
        engine_frame("Notice B"),
        engine_frame("Notice C"),
    ]
    .join("\n\n");
    let (handoff_content, prefix_bytes) = compose_inline(prefix, &notices);
    let host = handoff_marker_host(7, prefix_bytes);
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        cmd_call(1, &sid, "c1", "first"),
        cmd_result(2, &sid, "c1", true, None),
        event(
            3,
            &sid,
            "user_message",
            json!({ "content": engine_frame("Wake notice") }),
        ),
        cmd_call(4, &sid, "c2", "after wake"),
        cmd_result(5, &sid, "c2", true, None),
        event(6, &sid, "compacted", json!({ "turn_id": 1 })),
        event(
            7,
            &sid,
            "user_message",
            json!({ "content": handoff_content }),
        ),
    ];

    let (surface, _) = render_session(&host).await;
    let top = stream_children(&surface);
    assert_eq!(top.len(), 3);
    let UiNode::Box {
        children: first_turn,
        ..
    } = &top[0]
    else {
        panic!("expected first turn box");
    };
    assert_eq!(first_turn.len(), 3);
    assert!(contains_id(&first_turn[0], "tool-c1"));
    assert!(find_collapsible(&first_turn[1], &format!("session-events-{sid}-3")).is_some());
    assert!(contains_id(&top[1], "handoff-context-7"));
    assert!(find_collapsible(&top[2], &format!("session-events-{sid}-7")).is_some());
}

#[tokio::test]
async fn busy_trailing_stays_open_until_stream_draft_or_idle_even_with_missing_result() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.loop_running.lock().unwrap() = true;
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "user_message", json!({ "content": "work" })),
        cmd_call(2, &sid, "c1", "step 1"),
        cmd_result(3, &sid, "c1", true, None),
        cmd_call(4, &sid, "c2", "step 2"),
    ];

    let (busy_surface, _) = render_session(&host).await;
    assert!(find_collapsible(&busy_surface.root, &format!("session-events-{sid}-2")).is_none());
    assert!(find_collapsible(&busy_surface.root, "tool-c1").is_some());
    assert!(find_collapsible(&busy_surface.root, "tool-c2").is_some());

    host.kv.lock().unwrap().insert(
        ("exec_stream".to_owned(), sid.clone()),
        json!({ "text": "running...", "backend": "container" }),
    );
    let (exec_surface, _) = render_session(&host).await;
    assert!(find_collapsible(&exec_surface.root, &format!("session-events-{sid}-2")).is_none());

    host.kv.lock().unwrap().insert(
        ("loop_stream".to_owned(), sid.clone()),
        json!("Draft reply"),
    );
    let (stream_surface, _) = render_session(&host).await;
    let UiNode::Collapsible { title, .. } =
        find_collapsible(&stream_surface.root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "2 tool calls");

    host.kv
        .lock()
        .unwrap()
        .remove(&("loop_stream".to_owned(), sid.clone()));
    host.kv
        .lock()
        .unwrap()
        .remove(&("exec_stream".to_owned(), sid.clone()));
    *host.loop_running.lock().unwrap() = false;
    let (idle_surface, _) = render_session(&host).await;
    let UiNode::Collapsible { title, .. } =
        find_collapsible(&idle_surface.root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "2 tool calls");
}

#[tokio::test]
async fn busy_trailing_no_tool_run_stays_open_and_folds_when_idle() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.loop_running.lock().unwrap() = true;
    *host.session_events.lock().unwrap() = vec![
        event(1, &sid, "activity", json!({ "text": "One" })),
        event(2, &sid, "activity", json!({ "text": "Two" })),
        event(3, &sid, "activity", json!({ "text": "Three" })),
    ];

    let (busy_surface, _) = render_session(&host).await;
    assert!(find_collapsible(&busy_surface.root, &format!("session-events-{sid}-1")).is_none());

    *host.loop_running.lock().unwrap() = false;
    let (idle_surface, _) = render_session(&host).await;
    let UiNode::Collapsible { title, .. } =
        find_collapsible(&idle_surface.root, &format!("session-events-{sid}-1")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(title, "3 events · Three");
}

#[tokio::test]
async fn live_growth_preserves_neighbor_slots_and_stable_group_id() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let mut seq_events = vec![
        event(1, &sid, "assistant_message", json!({ "content": "before" })),
        event(2, &sid, "activity", json!({ "text": "e1" })),
    ];
    let after = event(10, &sid, "assistant_message", json!({ "content": "after" }));

    let mut snapshots = Vec::new();
    for step in 1..=4 {
        if step == 2 {
            seq_events.push(event(3, &sid, "activity", json!({ "text": "e2" })));
        } else if step == 3 {
            seq_events.push(event(4, &sid, "activity", json!({ "text": "e3" })));
        } else if step == 4 {
            seq_events.push(event(5, &sid, "activity", json!({ "text": "e4" })));
        }
        let mut full = seq_events.clone();
        full.push(after.clone());
        *host.session_events.lock().unwrap() = full;
        host.ui_state.session_events().clear();
        let (surface, _) = render_session(&host).await;
        snapshots.push(surface);
    }

    for surface in &snapshots {
        let top = stream_children(surface);
        assert_eq!(top.len(), 1);
        let UiNode::Box { children, .. } = &top[0] else {
            panic!("expected assistant turn box");
        };
        assert_eq!(children.len(), 3);
        let UiNode::Box { style, .. } = &children[1] else {
            panic!("expected tight wrapper slot");
        };
        assert_eq!(style.gap, Some(2));
        assert_eq!(style.hover_group, None);
    }
    let UiNode::Collapsible {
        id: id3, title: t3, ..
    } = find_collapsible(&snapshots[2].root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    let UiNode::Collapsible {
        id: id4, title: t4, ..
    } = find_collapsible(&snapshots[3].root, &format!("session-events-{sid}-2")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(id3, id4);
    assert_eq!(t3, "3 events · e3");
    assert_eq!(t4, "4 events · e4");
}

#[tokio::test]
async fn two_grouped_runs_in_same_seq_get_distinct_ids_and_pooled_gallery_is_boundary() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let combined = [
        engine_frame("A1"),
        engine_frame("A2"),
        engine_frame("A3"),
        owner_dm_frame("human break"),
        engine_frame("B1"),
        engine_frame("B2"),
        engine_frame("B3"),
    ]
    .join("\n\n");
    *host.session_events.lock().unwrap() = vec![event(
        7,
        &sid,
        "user_message",
        json!({ "content": combined, "images": [sample_image()] }),
    )];

    let (surface, _) = render_session(&host).await;
    let top = stream_children(&surface);
    assert_eq!(top.len(), 4);
    let id_a = format!("session-events-{sid}-7");
    let id_b = format!("session-events-{sid}-7-4");
    assert_ne!(id_a, id_b);
    let UiNode::Collapsible { title: title_a, .. } = find_collapsible(&top[0], &id_a).unwrap()
    else {
        unreachable!();
    };
    assert!(contains_id(&top[1], "user-7-3"));
    let UiNode::Collapsible { title: title_b, .. } = find_collapsible(&top[2], &id_b).unwrap()
    else {
        unreachable!();
    };
    assert!(contains_id(&top[3], "user-imgs-7-images"));
    assert_eq!(title_a, "3 events · A3");
    assert_eq!(title_b, "3 events · B3");
}

#[tokio::test]
async fn equal_seq_across_two_sessions_produces_distinct_group_ids() {
    let host = FakeHost::default();
    let created = setup_room(&host).await;
    let room_id = &created.room.id;
    let a = start_child(&host, room_id, "alpha", &created.root_session.id).await;
    let b = start_child(&host, room_id, "beta", &created.root_session.id).await;
    let sid_a = &a.session.id;
    let sid_b = &b.session.id;
    *host.session_events.lock().unwrap() = vec![
        event(1, sid_a, "activity", json!({ "text": "a1" })),
        event(2, sid_a, "activity", json!({ "text": "a2" })),
        event(3, sid_a, "activity", json!({ "text": "a3" })),
        event(1, sid_b, "activity", json!({ "text": "b1" })),
        event(2, sid_b, "activity", json!({ "text": "b2" })),
        event(3, sid_b, "activity", json!({ "text": "b3" })),
    ];

    host.set_selection(Some(room_id.as_str()), Some(sid_a.as_str()));
    let (surf_a, _) = render_session(&host).await;
    host.set_selection(Some(room_id.as_str()), Some(sid_b.as_str()));
    let (surf_b, _) = render_session(&host).await;

    let id_a = format!("session-events-{sid_a}-1");
    let id_b = format!("session-events-{sid_b}-1");
    assert_ne!(id_a, id_b);
    assert!(find_collapsible(&surf_a.root, &id_a).is_some());
    assert!(find_collapsible(&surf_b.root, &id_b).is_some());
}

fn single_quiet_fold<'a>(
    surface: &'a UiSurface,
    expected_id: &str,
    expected_title: &str,
    expected_len: usize,
) -> &'a [UiNode] {
    let top = stream_children(surface);
    assert_eq!(top.len(), 1);
    let UiNode::Box {
        children: turn_items,
        ..
    } = &top[0]
    else {
        panic!("expected single turn box");
    };
    assert_eq!(turn_items.len(), 1);
    let UiNode::Box {
        children: wrapped, ..
    } = &turn_items[0]
    else {
        panic!("expected event run wrapper");
    };
    assert_eq!(wrapped.len(), 1);
    let UiNode::Collapsible {
        id,
        title,
        children,
        ..
    } = &wrapped[0]
    else {
        panic!("expected folded collapsible");
    };
    assert_eq!(id, expected_id);
    assert_eq!(title, expected_title);
    assert_eq!(children.len(), expected_len);
    children.as_slice()
}

#[tokio::test]
async fn work_only_user_messages_grow_one_quiet_fold_with_stable_id_and_order() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    let group_id = format!("session-events-{sid}-1");
    let notices = [
        "Notice 1",
        "Notice 2",
        "Notice 3",
        "Notice 4",
        "Box started",
    ];
    let initial = notices
        .into_iter()
        .map(engine_frame)
        .collect::<Vec<_>>()
        .join("\n\n");
    *host.session_events.lock().unwrap() = vec![event(
        1,
        &sid,
        "user_message",
        json!({ "content": initial }),
    )];

    let (five, _) = render_session(&host).await;
    single_quiet_fold(&five, &group_id, "5 events · Box started", 5);

    host.session_events.lock().unwrap().push(event(
        2,
        &sid,
        "user_message",
        json!({ "content": engine_frame("turn ended; it is waiting for 2 jobs.") }),
    ));
    host.ui_state.session_events().clear();
    let (six, _) = render_session(&host).await;
    single_quiet_fold(
        &six,
        &group_id,
        "6 events · turn ended; it is waiting for 2 jobs.",
        6,
    );

    host.session_events.lock().unwrap().push(event(
        3,
        &sid,
        "user_message",
        json!({ "content": engine_frame("Context update") }),
    ));
    host.ui_state.session_events().clear();
    let (seven, _) = render_session(&host).await;
    let rows = single_quiet_fold(&seven, &group_id, "7 events · Context update", 7);
    let expected = [
        "Notice 1",
        "Notice 2",
        "Notice 3",
        "Notice 4",
        "Box started",
        "turn ended; it is waiting for 2 jobs.",
        "Context update",
    ];
    for (row, text) in rows.iter().zip(expected) {
        assert!(serde_json::to_string(row).unwrap().contains(text));
    }
}

#[tokio::test]
async fn tool_runs_stay_split_with_separate_timing_across_quiet_wake_user_message() {
    let host = FakeHost::default();
    let (_, sid) = setup_lead(&host).await;
    *host.session_events.lock().unwrap() = vec![
        cmd_call(1, &sid, "c1", "build"),
        cmd_result(2, &sid, "c1", true, Some((1_000, 2_500))),
        cmd_call(3, &sid, "c2", "test"),
        cmd_result(4, &sid, "c2", true, Some((2_500, 4_000))),
        event(
            5,
            &sid,
            "user_message",
            json!({ "content": engine_frame("Wake notice") }),
        ),
        cmd_call(6, &sid, "c3", "verify"),
        cmd_result(7, &sid, "c3", true, Some((100_000, 101_200))),
    ];

    let (surface, _) = render_session(&host).await;
    let UiNode::Collapsible {
        title: first_title,
        children: first_rows,
        ..
    } = find_collapsible(&surface.root, &format!("session-events-{sid}-1")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(first_title, "2 tool calls · 3.0s");
    assert_eq!(first_rows.len(), 2);
    assert!(contains_id(&first_rows[0], "tool-c1"));
    assert!(contains_id(&first_rows[1], "tool-c2"));

    let UiNode::Collapsible {
        title: second_title,
        children: second_rows,
        ..
    } = find_collapsible(&surface.root, &format!("session-events-{sid}-5")).unwrap()
    else {
        unreachable!();
    };
    assert_eq!(second_title, "1 tool call · 1.2s");
    assert_eq!(second_rows.len(), 2);
    assert!(
        serde_json::to_string(&second_rows[0])
            .unwrap()
            .contains("Wake notice")
    );
    assert!(contains_id(&second_rows[1], "tool-c3"));
}
