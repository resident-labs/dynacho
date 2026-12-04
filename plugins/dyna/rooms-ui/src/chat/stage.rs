use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use dyna_room::api::SessionSummary;
use dyna_room::types::SessionState;
use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes, SessionEvent};
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_contracts::tools::{TurnStatusReq, TurnStatusRes};
use nacho_contracts::ui::{Axis, NodeStyle, TextSize, UiNode, UiTone};
use serde::Deserialize;
use serde_json::{Value, json};

use super::composer::{
    ComposerData, ProfileOption, composer_surface, profile_picker, runtime_picker,
};
use super::events;
use super::host::{CallBytes, join2, unavailable};
use super::nodes;
use super::pending;
use crate::host::{Host, HostError, call_json};
use crate::manifest::PROFILES_SERVICE;

const SCROLL_ID_PREFIX: &str = "dyna.rooms.session-scroll.";
const COMPOSER_FIELD_PREFIX: &str = "dyna.rooms.session-composer.";
const EVENT_PAGE_LIMIT: usize = 1000;
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

struct CachedEventUi {
    session_id: String,
    fingerprint: (usize, u64),
    nodes: Vec<UiNode>,
    last_error: Option<String>,
}

enum LoadedEvents {
    Empty,
    Cached {
        nodes: Vec<UiNode>,
        last_error: Option<String>,
    },
    Fresh {
        session_id: String,
        fingerprint: (usize, u64),
        events: Vec<SessionEvent>,
    },
}

impl LoadedEvents {
    fn into_nodes(self, place: &events::PostPlace<'_>) -> (Vec<UiNode>, Option<String>) {
        match self {
            Self::Empty => (Vec::new(), None),
            Self::Cached { nodes, last_error } => (nodes, last_error),
            Self::Fresh {
                session_id,
                fingerprint,
                events,
            } => {
                let built = events::build(&events, place);
                let last_error = events::last_error_message(&events);
                store_events_cache(CachedEventUi {
                    session_id,
                    fingerprint,
                    nodes: built.clone(),
                    last_error: last_error.clone(),
                });
                (built, last_error)
            }
        }
    }
}

fn events_cache() -> &'static Mutex<Option<CachedEventUi>> {
    static CACHE: OnceLock<Mutex<Option<CachedEventUi>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn store_events_cache(entry: CachedEventUi) {
    *events_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(entry);
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn parse_events_bytes(bytes: &[u8]) -> Option<Vec<SessionEvent>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    serde_json::from_slice::<GetEventsRes>(bytes)
        .ok()
        .map(|res| res.events)
}

fn push_retained(retained: &mut VecDeque<SessionEvent>, page: Vec<SessionEvent>) {
    let evict = retained
        .len()
        .saturating_add(page.len())
        .saturating_sub(EVENT_PAGE_LIMIT);
    retained.drain(..evict.min(retained.len()));
    let skip = page.len().saturating_sub(EVENT_PAGE_LIMIT);
    retained.extend(page.into_iter().skip(skip));
}

enum PageStep {
    Done,
    Continue(u64),
    Failed,
}

fn apply_events_page(
    retained: &mut VecDeque<SessionEvent>,
    raw: &[u8],
    cursor: u64,
) -> PageStep {
    let Some(page) = parse_events_bytes(raw) else {
        return PageStep::Failed;
    };
    let Some(last_seq) = page.last().map(|event| event.seq) else {
        return PageStep::Done;
    };
    if last_seq <= cursor {
        return PageStep::Failed;
    }
    let page_len = page.len();
    push_retained(retained, page);
    if page_len < EVENT_PAGE_LIMIT {
        PageStep::Done
    } else {
        PageStep::Continue(last_seq)
    }
}

pub(crate) async fn stage<H: Host + ?Sized>(
    host: &H,
    place: &events::PostPlace<'_>,
    selected: &SessionSummary,
    room_runtime: Option<&str>,
    panel: Option<UiNode>,
) -> Result<UiNode, HostError> {
    let session_id = place.session_id;
    let (loaded_events, running) = join2(
        load_events(host, session_id),
        turn_running(host, Some(session_id)),
    )
    .await;
    let loaded_events = loaded_events?;
    let (stream_draft, exec_draft) = load_live_drafts(host, session_id, running).await;
    let (mut transcript, last_error) = loaded_events.into_nodes(place);
    let session = &selected.session;
    let queued = pending::owner_pending(
        host,
        &session.room_id,
        session_id,
        selected.busy,
        last_error.as_deref(),
    )
    .await;
    transcript.extend(queued);
    let bottom_left = if session.state == SessionState::Closed {
        Vec::new()
    } else {
        let (profiles, runtimes) = join2(load_profiles(host), load_runtimes(host)).await;
        vec![
            profile_picker(session, &profiles),
            runtime_picker(session, room_runtime, &runtimes),
        ]
    };
    let composer = ComposerData {
        field_id: format!("{COMPOSER_FIELD_PREFIX}{session_id}"),
        name: session.name.clone(),
        action_id: "rooms.post_dm",
        running,
        attachment_scope: Some(session.room_id.clone()),
        bottom_left,
        suggest: Vec::new(),
    };
    let main = vec![
        stream(
            format!("{SCROLL_ID_PREFIX}{session_id}"),
            transcript,
            running,
            stream_draft.as_deref(),
            exec_draft.as_ref(),
        ),
        dock(composer, None),
    ];
    Ok(stage_body(main, panel))
}

fn stage_body(main: Vec<UiNode>, panel: Option<UiNode>) -> UiNode {
    let mut cols = vec![nodes::stage(main)];
    cols.extend(panel);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            full_height: true,
            ..NodeStyle::default()
        },
        cols,
    )
}

pub(crate) fn feed_stage(
    scroll_id: String,
    children: Vec<UiNode>,
    composer: ComposerData,
    quote: Option<UiNode>,
) -> UiNode {
    nodes::stage(vec![
        stream(scroll_id, children, false, None, None),
        dock(composer, quote),
    ])
}

async fn load_live_drafts<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    running: bool,
) -> (Option<String>, Option<ExecStreamDraft>) {
    if !running {
        return (None, None);
    }
    let sid = Some(session_id);
    join2(load_stream_draft(host, sid), load_exec_stream(host, sid)).await
}

async fn fetch_events_page<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    after_seq: u64,
) -> Option<Vec<u8>> {
    let request = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq,
        limit: (after_seq > 0).then_some(EVENT_PAGE_LIMIT),
    };
    let input = serde_json::to_vec(&request).ok()?;
    host.call_bytes(services::SESSION, "get_events", input)
        .await
        .ok()
}

async fn load_events<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<LoadedEvents, HostError> {
    let mut cursor = 0;
    let mut total_bytes: usize = 0;
    let mut hash = FNV_OFFSET_BASIS;
    let mut retained = VecDeque::new();
    loop {
        let Some(raw) = fetch_events_page(host, session_id, cursor).await else {
            return Ok(LoadedEvents::Empty);
        };
        total_bytes = total_bytes.wrapping_add(raw.len());
        hash = fnv1a_update(fnv1a_update(hash, &raw), &[0xff]);
        match apply_events_page(&mut retained, &raw, cursor) {
            PageStep::Continue(next) => cursor = next,
            PageStep::Done => break,
            PageStep::Failed => return Ok(LoadedEvents::Empty),
        }
    }
    let fingerprint = (total_bytes, hash);
    {
        let guard = events_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref()
            && cached.session_id == session_id
            && cached.fingerprint == fingerprint
        {
            return Ok(LoadedEvents::Cached {
                nodes: cached.nodes.clone(),
                last_error: cached.last_error.clone(),
            });
        }
    }
    Ok(LoadedEvents::Fresh {
        session_id: session_id.to_owned(),
        fingerprint,
        events: Vec::from(retained),
    })
}

async fn load_stream_draft<H: Host + ?Sized>(host: &H, session_id: Option<&str>) -> Option<String> {
    let session_id = session_id?;
    let request = KvGetReq {
        namespace: "loop_stream".to_owned(),
        key: session_id.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request)
        .await
        .ok()?;
    response
        .value
        .and_then(|val| val.as_str().map(str::to_owned))
        .filter(|text| !text.is_empty())
}

struct ExecStreamDraft {
    text: String,
    backend: Option<String>,
}

async fn load_exec_stream<H: Host + ?Sized>(
    host: &H,
    session_id: Option<&str>,
) -> Option<ExecStreamDraft> {
    let session_id = session_id?;
    let request = KvGetReq {
        namespace: "exec_stream".to_owned(),
        key: session_id.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request)
        .await
        .ok()?;
    let val = response.value?;
    let text = val.get("text").and_then(Value::as_str)?.to_owned();
    if text.trim().is_empty() {
        return None;
    }
    let backend = val
        .get("backend")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(ExecStreamDraft { text, backend })
}

#[derive(Deserialize)]
struct ProfilesRes {
    #[serde(default)]
    profiles: Vec<ProfileOption>,
}

async fn load_profiles<H: Host + ?Sized>(host: &H) -> Vec<ProfileOption> {
    call_json::<_, _, ProfilesRes>(host, PROFILES_SERVICE, "list", &json!({}))
        .await
        .map_or_else(|_| Vec::new(), |res| res.profiles)
}

async fn load_runtimes<H: Host + ?Sized>(host: &H) -> nacho_contracts::runtime::ListRuntimesRes {
    call_json::<_, _, nacho_contracts::runtime::ListRuntimesRes>(
        host,
        services::RUNTIMES,
        "list",
        &Value::Null,
    )
    .await
    .unwrap_or_else(|_| nacho_contracts::runtime::ListRuntimesRes {
        runtimes: Vec::new(),
        default_runtime_id: "local".to_owned(),
    })
}

pub(crate) async fn turn_running<H: Host + ?Sized>(host: &H, session_id: Option<&str>) -> bool {
    let Some(session_id) = session_id else {
        return false;
    };
    let request = TurnStatusReq {
        session_id: session_id.to_owned(),
    };
    match call_json::<_, _, TurnStatusRes>(host, services::RUNTIMES, "turn_status", &request).await
    {
        Ok(response) => response.running,
        Err(error) if unavailable(&error) => {
            call_json::<_, _, TurnStatusRes>(host, services::LOOP, "turn_status", &request)
                .await
                .is_ok_and(|response| response.running)
        }
        Err(_) => false,
    }
}

fn stream(
    scroll_id: String,
    mut children: Vec<UiNode>,
    running: bool,
    draft: Option<&str>,
    exec_draft: Option<&ExecStreamDraft>,
) -> UiNode {
    let mut live_items = Vec::new();
    if let Some(exec) = exec_draft {
        live_items.push(live_exec_output(exec));
    }
    if let Some(text) = draft {
        live_items.push(live_draft(text));
    }
    if running {
        live_items.push(running_row(draft.is_some(), exec_draft.is_some()));
    }
    if children.is_empty() && live_items.is_empty() {
        children.push(nodes::text("No messages yet", TextSize::Sm, UiTone::Muted));
    }
    if !live_items.is_empty() {
        append_live_items(&mut children, live_items);
    }
    let inner = nodes::centered(736, 18, children);
    UiNode::Scroll {
        id: scroll_id,
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            padding_x: Some(24),
            padding_y: Some(24),
            animation: Some(nodes::fade_in()),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::VirtualizedTail,
        on_near_start: None,
        on_near_end: None,
        children: vec![inner],
    }
}

fn append_live_items(children: &mut Vec<UiNode>, live_items: Vec<UiNode>) {
    if let Some(UiNode::Box {
        style,
        children: last_children,
    }) = children.last_mut()
        && style.gap == Some(6)
        && style.hover_group.is_none()
    {
        last_children.extend(live_items);
        return;
    }
    children.push(nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            ..NodeStyle::default()
        },
        live_items,
    ));
}

fn live_exec_output(exec: &ExecStreamDraft) -> UiNode {
    let subtitle = exec.backend.as_deref().and_then(|b| {
        if b.contains("container") {
            Some("container".to_owned())
        } else if b.contains("shell") || b.contains("isolate") {
            Some("isolate".to_owned())
        } else {
            None
        }
    });
    UiNode::Collapsible {
        id: "exec-live-stream".to_owned(),
        title: "Live output".to_owned(),
        subtitle,
        trailing: Some("running".to_owned()),
        icon: Some("terminal".to_owned()),
        tone: UiTone::Default,
        default_open: true,
        live: true,
        children: vec![UiNode::Code {
            value: exec.text.clone(),
            language: None,
        }],
    }
}

fn live_draft(text: &str) -> UiNode {
    let mut anim = nodes::fade_in();
    anim.live = true;
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            hover_group: Some("assistant-live-stream".to_owned()),
            animation: Some(anim),
            ..NodeStyle::default()
        },
        vec![UiNode::Markdown {
            id: "assistant-live-stream".to_owned(),
            content: text.to_owned(),
            stream_smooth: true,
        }],
    )
}

fn running_row(streaming: bool, exec_streaming: bool) -> UiNode {
    let label = if exec_streaming {
        "Running command..."
    } else if streaming {
        "Streaming..."
    } else {
        "Thinking..."
    };
    crate::ui::busy_marker(Some(label))
}

fn dock(composer: ComposerData, above: Option<UiNode>) -> UiNode {
    let surface = composer_surface(composer);
    let mut rows: Vec<UiNode> = above.into_iter().collect();
    rows.push(surface);
    let inner = nodes::centered(736, 8, rows);
    nodes::boxed(
        NodeStyle {
            padding_x: Some(24),
            padding_y: Some(12),
            ..NodeStyle::default()
        },
        vec![inner],
    )
}
