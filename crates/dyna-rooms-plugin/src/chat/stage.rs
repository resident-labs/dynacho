use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use nacho_contracts::projects::{GitStatusRes, ProjectInfo};
use nacho_contracts::runtime::RuntimeTarget;
use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes, ListSessionsRes, SessionEvent, SessionMeta};
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_contracts::tools::{TurnStatusReq, TurnStatusRes};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode,
    UiTone, WindowRegion,
};
use nacho_contracts::workspace::{SnapshotReq, SnapshotRes};
use serde::Deserialize;
use serde_json::{Value, json};

use super::events;
use super::nodes::{self, Action};
use super::stubs::projects::{self, ProjectsView};
use super::stubs::providers::{self, ProvidersView};
use super::stubs::runtime::{self, RuntimeView};
use super::stubs::state::{self, StudioState};
use super::stubs::{CallBytes, join2};
use crate::host::{Host, HostError, call_json};

pub(crate) use super::composer::{model_choice_items, reasoning_side_panel};
use super::composer::{ComposerData, composer_surface, hero};

struct CachedEventUi {
    session_id: String,
    fingerprint: (usize, u64),
    has_events: bool,
    files: BTreeMap<String, usize>,
    nodes: Vec<UiNode>,
}

enum LoadedEvents {
    Empty,
    Cached {
        session_id: String,
        fingerprint: (usize, u64),
        has_events: bool,
        files: BTreeMap<String, usize>,
        nodes: Vec<UiNode>,
        raw: Vec<u8>,
    },
    Fresh {
        session_id: String,
        fingerprint: (usize, u64),
        events: Vec<SessionEvent>,
    },
}

impl LoadedEvents {
    fn has_events(&self) -> bool {
        match self {
            Self::Empty => false,
            Self::Cached { has_events, .. } => *has_events,
            Self::Fresh { events, .. } => !events.is_empty(),
        }
    }

    fn into_nodes(self, files: &BTreeMap<String, usize>) -> Vec<UiNode> {
        match self {
            Self::Empty => Vec::new(),
            Self::Cached {
                session_id,
                fingerprint,
                has_events,
                files: cached_files,
                nodes,
                raw,
            } => {
                if &cached_files == files {
                    return nodes;
                }
                let events = parse_events_bytes(&raw);
                let built = events::build(&events, files);
                store_events_cache(CachedEventUi {
                    session_id,
                    fingerprint,
                    has_events,
                    files: files.clone(),
                    nodes: built.clone(),
                });
                built
            }
            Self::Fresh {
                session_id,
                fingerprint,
                events,
            } => {
                let has_events = !events.is_empty();
                let built = events::build(&events, files);
                store_events_cache(CachedEventUi {
                    session_id,
                    fingerprint,
                    has_events,
                    files: files.clone(),
                    nodes: built.clone(),
                });
                built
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

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn parse_events_bytes(bytes: &[u8]) -> Vec<SessionEvent> {
    if bytes.is_empty() {
        return Vec::new();
    }
    serde_json::from_slice::<GetEventsRes>(bytes)
        .map(|res| res.events)
        .unwrap_or_default()
}

#[derive(Debug, Default, Deserialize)]
struct RenderSlotRes {
    #[serde(default)]
    nodes: Vec<UiNode>,
}

pub(crate) async fn shell_slot<H: Host>(host: &H, slot: &str) -> Vec<UiNode> {
    call_json::<_, _, RenderSlotRes>(host, "service.ui.shell", "render_slot", &json!({ "slot": slot }))
        .await
        .map_or_else(|_| Vec::new(), |res| res.nodes)
}

fn is_drawer_open(drawer: &str) -> bool {
    !drawer.is_empty() && drawer != "closed"
}

pub(crate) async fn stage<H: Host>(host: &H) -> Result<UiNode, HostError> {
    let studio = state::load(host).await?;
    let sid = studio.selected_session_id.as_deref();
    let (((sessions, runtimes), (providers, projects)), (loaded_events, running)) = join2(
        join2(
            join2(load_sessions(host), runtime::view(host, sid)),
            join2(
                providers::load(host, &studio.selected_provider_id),
                projects::load(host),
            ),
        ),
        join2(load_events(host, &studio), turn_running(host, sid)),
    )
    .await;
    let loaded_events = loaded_events?;
    let (stream_draft, exec_draft) = load_live_drafts(host, &studio, running).await;
    let has_messages = loaded_events.has_events() || stream_draft.is_some();
    let (files, git) = load_thread_extras(host, &studio, &projects, has_messages).await?;
    let (header_extra, composer_top) = join2(
        shell_slot(host, "header_extra"),
        shell_slot(host, "composer_top"),
    )
    .await;
    let drawer_nodes = if has_messages && is_drawer_open(&studio.drawer) {
        shell_slot(host, "right_drawer").await
    } else {
        Vec::new()
    };
    let title = thread_title(&studio, &sessions);
    let parent_link = subagent_parent(&studio, &sessions);
    let mut main = Vec::new();
    if let Some(message) = &studio.status_banner {
        main.push(banner_row(message));
    }
    if !has_messages {
        main.push(hero(&runtimes, &providers, &projects));
    } else {
        let event_nodes = loaded_events.into_nodes(&files);
        main.push(stream(
            event_nodes,
            running,
            stream_draft.as_deref(),
            exec_draft.as_ref(),
        ));
        main.push(dock(&runtimes, &providers, &projects, running, composer_top));
    }
    let top = header(HeaderData {
        title: &title,
        parent: parent_link.as_ref(),
        active: &runtimes.active,
        project: projects.active.as_ref(),
        git: &git,
        studio: &studio,
        has_messages,
        header_extra,
    });
    Ok(nodes::stage(vec![top, stage_body(main, drawer_nodes)]))
}

async fn load_live_drafts<H: Host>(
    host: &H,
    studio: &StudioState,
    running: bool,
) -> (Option<String>, Option<ExecStreamDraft>) {
    if !running {
        return (None, None);
    }
    let sid = studio.selected_session_id.as_deref();
    join2(load_stream_draft(host, sid), load_exec_stream(host, sid)).await
}

#[derive(serde::Deserialize)]
struct FileSizesRes {
    files: BTreeMap<String, usize>,
}

async fn load_thread_extras<H: Host>(
    host: &H,
    studio: &StudioState,
    projects: &ProjectsView,
    has_messages: bool,
) -> Result<(BTreeMap<String, usize>, GitStatusRes), HostError> {
    if !has_messages {
        return Ok((BTreeMap::new(), GitStatusRes::default()));
    }
    let (files, git) = join2(load_files(host, studio), project_status(host, projects)).await;
    Ok((files?, git))
}

fn banner_row(message: &str) -> UiNode {
    nodes::boxed(
        NodeStyle {
            padding_x: Some(20),
            padding_y: Some(10),
            ..NodeStyle::default()
        },
        vec![banner(message)],
    )
}

fn stage_body(main: Vec<UiNode>, drawer_nodes: Vec<UiNode>) -> UiNode {
    let mut cols = vec![nodes::stage(main)];
    cols.extend(drawer_nodes);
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

async fn load_sessions<H: Host>(host: &H) -> Vec<SessionMeta> {
    call_json::<_, _, ListSessionsRes>(host, services::SESSION, "list_sessions", &Value::Null)
        .await
        .map_or_else(|_| Vec::new(), |response| response.sessions)
}

async fn load_events<H: Host>(
    host: &H,
    studio: &StudioState,
) -> Result<LoadedEvents, HostError> {
    let Some(session_id) = studio.selected_session_id.clone() else {
        return Ok(LoadedEvents::Empty);
    };
    let request = GetEventsReq {
        session_id: session_id.clone(),
        after_seq: 0,
        limit: None,
    };
    let Ok(input) = serde_json::to_vec(&request) else {
        return Ok(LoadedEvents::Empty);
    };
    let Ok(raw) = host.call_bytes(services::SESSION, "get_events", input).await else {
        return Ok(LoadedEvents::Empty);
    };
    let fingerprint = (raw.len(), fnv1a_64(&raw));
    {
        let guard = events_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref()
            && cached.session_id == session_id
            && cached.fingerprint == fingerprint
        {
            return Ok(LoadedEvents::Cached {
                session_id,
                fingerprint,
                has_events: cached.has_events,
                files: cached.files.clone(),
                nodes: cached.nodes.clone(),
                raw,
            });
        }
    }
    let events = parse_events_bytes(&raw);
    Ok(LoadedEvents::Fresh {
        session_id,
        fingerprint,
        events,
    })
}

async fn load_files<H: Host>(
    host: &H,
    studio: &StudioState,
) -> Result<BTreeMap<String, usize>, HostError> {
    let Some(session_id) = studio.selected_session_id.clone() else {
        return Ok(BTreeMap::new());
    };
    let request = SnapshotReq { session_id };
    if let Ok(response) =
        call_json::<_, _, FileSizesRes>(host, services::WORKSPACE, "file_sizes", &request).await
    {
        return Ok(response.files);
    }
    match call_json::<_, _, SnapshotRes>(host, services::WORKSPACE, "snapshot", &request).await {
        Ok(response) => Ok(response
            .files
            .into_iter()
            .map(|(path, body)| (path, body.len()))
            .collect()),
        Err(_) => Ok(BTreeMap::new()),
    }
}

async fn load_stream_draft<H: Host>(host: &H, session_id: Option<&str>) -> Option<String> {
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

async fn load_exec_stream<H: Host>(host: &H, session_id: Option<&str>) -> Option<ExecStreamDraft> {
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

pub(crate) async fn turn_running<H: Host>(host: &H, session_id: Option<&str>) -> bool {
    let Some(session_id) = session_id else {
        return false;
    };
    let request = TurnStatusReq {
        session_id: session_id.to_owned(),
    };
    match call_json::<_, _, TurnStatusRes>(host, services::RUNTIMES, "turn_status", &request).await
    {
        Ok(response) => response.running,
        Err(error) if runtime::unavailable(&error) => {
            call_json::<_, _, TurnStatusRes>(host, services::LOOP, "turn_status", &request)
                .await
                .is_ok_and(|response| response.running)
        }
        Err(_) => false,
    }
}

async fn project_status<H: Host>(host: &H, projects: &ProjectsView) -> GitStatusRes {
    match &projects.active {
        Some(project) => projects::status(host, &project.id).await,
        None => GitStatusRes::default(),
    }
}

fn thread_title(studio: &StudioState, sessions: &[SessionMeta]) -> String {
    let selected = studio.selected_session_id.as_deref();
    let raw = sessions
        .iter()
        .find(|session| Some(session.id.as_str()) == selected)
        .map_or_else(|| "New Thread".to_owned(), |session| session.title.clone());
    let single: String = raw.split_whitespace().collect::<Vec<&str>>().join(" ");
    if single.is_empty() {
        "New Thread".to_owned()
    } else {
        single
    }
}

fn banner_style(message: &str) -> (&'static str, UiTone, SurfaceBg) {
    let lower = message.to_ascii_lowercase();
    let is_error = [
        "error",
        "failed",
        "invalid",
        "missing",
        "could not",
        "enter an api key",
        "unauthorized",
        "forbidden",
        "unreachable",
        "timed out",
        "http 4",
        "http 5",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if is_error {
        return ("circle-alert", UiTone::Danger, SurfaceBg::DangerSoft);
    }
    let is_success = [
        "connected",
        "saved",
        "synced",
        "updated",
        "disconnected",
        "activated",
        "removed",
        "cleared",
        "loaded",
    ]
    .iter()
    .any(|needle| lower.starts_with(needle));
    if is_success {
        return ("circle-check", UiTone::Success, SurfaceBg::SuccessSoft);
    }
    ("triangle-alert", UiTone::Warning, SurfaceBg::WarningSoft)
}

pub(crate) fn banner(message: &str) -> UiNode {
    let (icon_name, tone, bg) = banner_style(message);
    let dismiss = Action::new("conv-banner-dismiss", "service.ui.shell", "dismiss_banner")
        .icon("x")
        .tooltip("Dismiss")
        .variant(ButtonVariant::Icon)
        .build();
    let left = nodes::row(
        8,
        vec![
            nodes::icon(icon_name, 14, tone),
            nodes::text(message, TextSize::Xs, UiTone::Default),
        ],
    );
    let style = NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        gap: Some(10),
        padding_x: Some(14),
        padding_y: Some(10),
        radius: Some(10),
        bg: Some(bg),
        border: Some(BorderSide::All),
        animation: Some(nodes::menu_slide_down()),
        ..NodeStyle::default()
    };
    nodes::boxed(style, vec![left, dismiss])
}

fn subagent_parent(studio: &StudioState, sessions: &[SessionMeta]) -> Option<(String, String)> {
    let selected = studio.selected_session_id.as_deref()?;
    let current = sessions.iter().find(|s| s.id == selected)?;
    if !current.is_subagent() {
        return None;
    }
    let parent_id = current.parent_session_id.as_deref()?;
    let parent_title = sessions
        .iter()
        .find(|s| s.id == parent_id)
        .map_or_else(|| "Parent thread".to_owned(), |s| clean_title(&s.title, 26));
    Some((parent_id.to_owned(), parent_title))
}

fn clean_title(raw: &str, max_chars: usize) -> String {
    let single: String = raw.split_whitespace().collect::<Vec<&str>>().join(" ");
    if single.chars().count() <= max_chars {
        return single;
    }
    let prefix: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

struct HeaderData<'a> {
    title: &'a str,
    parent: Option<&'a (String, String)>,
    active: &'a RuntimeTarget,
    project: Option<&'a ProjectInfo>,
    git: &'a GitStatusRes,
    studio: &'a StudioState,
    has_messages: bool,
    header_extra: Vec<UiNode>,
}

fn header(data: HeaderData<'_>) -> UiNode {
    let project_name = data
        .project
        .map_or("Workspace", |project| project.name.as_str());
    let mut left = Vec::new();
    if !data.studio.sidebar_open {
        left.push(UiNode::WindowControls);
    }
    if let Some((parent_id, parent_title)) = data.parent {
        let back = Action::new("conv-back-parent", "service.ui.shell", "select_session")
            .icon("arrow-left")
            .label(parent_title)
            .tooltip("Back to parent thread")
            .variant(ButtonVariant::Ghost)
            .payload(json!({ "session_id": parent_id }))
            .build();
        left.push(nodes::row(
            6,
            vec![
                back,
                nodes::text("/", TextSize::Sm, UiTone::Muted),
                nodes::badge("Subagent", UiTone::Accent),
                nodes::bold(data.title, TextSize::Sm, UiTone::Default),
            ],
        ));
    } else {
        left.push(nodes::row(
            6,
            vec![
                nodes::icon("folder", 13, UiTone::Muted),
                nodes::text(project_name, TextSize::Sm, UiTone::Muted),
                nodes::text("/", TextSize::Sm, UiTone::Muted),
                nodes::bold(data.title, TextSize::Sm, UiTone::Default),
            ],
        ));
    }
    if data.has_messages {
        left.push(nodes::badge(data.active.label.as_str(), UiTone::Muted));
    }
    let mut right = data.header_extra;
    if data.has_messages {
        let drawer_open = is_drawer_open(&data.studio.drawer);
        right.push(right_actions(data.git, drawer_open));
    }
    let bar_children = vec![nodes::row(10, left), nodes::row(8, right)];
    nodes::boxed(header_style(), bar_children)
}

fn header_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        height: Some(46),
        padding_x: Some(18),
        border: Some(BorderSide::Bottom),
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        window_region: WindowRegion::Drag,
        ..NodeStyle::default()
    }
}

fn right_actions(git: &GitStatusRes, drawer_open: bool) -> UiNode {
    let dirty = git.total_additions + git.total_deletions > 0;
    let mut toggle = Action::new("conv-drawer-changes", "service.ui.shell", "toggle_panel")
        .icon(if dirty { "file-diff" } else { "file-code" })
        .tooltip(if drawer_open {
            "Hide workbench"
        } else {
            "Show workbench"
        })
        .variant(if dirty || drawer_open {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Icon
        });
    if dirty {
        toggle = toggle.label(&format!("+{} -{}", git.total_additions, git.total_deletions));
    }
    toggle.build()
}


fn stream(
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
    if !live_items.is_empty() {
        append_live_items(&mut children, live_items);
    }
    let inner = nodes::centered(736, 18, children);
    UiNode::Scroll {
        id: "chat-scroll".to_owned(),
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
    UiNode::Spinner {
        label: Some(label.to_owned()),
        size: None,
    }
}

fn dock(
    runtimes: &RuntimeView,
    providers: &ProvidersView,
    projects: &ProjectsView,
    running: bool,
    composer_top: Vec<UiNode>,
) -> UiNode {
    let surface = composer_surface(ComposerData {
        runtimes,
        providers,
        projects,
        running,
    });
    let mut children = composer_top;
    children.push(surface);
    let inner = nodes::centered(736, 8, children);
    nodes::boxed(
        NodeStyle {
            padding_x: Some(24),
            padding_y: Some(12),
            ..NodeStyle::default()
        },
        vec![inner],
    )
}
