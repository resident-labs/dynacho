use dyna_room::api::{SessionDeferred, SessionSummary};
use dyna_room::types::SessionState;
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_contracts::tools::{TurnStatusReq, TurnStatusRes};
use nacho_contracts::ui::{Align, Axis, ButtonVariant, NodeStyle, TextSize, UiNode, UiTone};
use serde::Deserialize;
use serde_json::{Value, json};

use super::composer::{
    ComposerData, ProfileOption, composer_surface, profile_picker, runtime_picker,
};
use super::events;
use super::history::{self, SessionEventsCache};
use super::host::{join2, unavailable};
use super::nodes;
use super::pending;
use crate::host::{Host, call_json};
use crate::manifest::PROFILES_SERVICE;
use crate::ui::UI_SERVICE;

const SCROLL_ID_PREFIX: &str = "dyna.rooms.session-scroll.";
const COMPOSER_FIELD_PREFIX: &str = "dyna.rooms.session-composer.";

pub(crate) struct StageInput<'a> {
    pub(crate) place: &'a events::PostPlace<'a>,
    pub(crate) selected: &'a SessionSummary,
    pub(crate) room_runtime: Option<&'a str>,
    pub(crate) panel: Option<UiNode>,
}

pub(crate) async fn stage<H: Host + ?Sized>(
    cache: &SessionEventsCache,
    host: &H,
    input: StageInput<'_>,
) -> UiNode {
    let session_id = input.place.session_id;
    let (loaded_events, running) = join2(
        history::load(cache, host, session_id),
        turn_running(host, Some(session_id)),
    )
    .await;
    let (stream_draft, exec_draft) = load_live_drafts(host, session_id, running).await;
    let keep_trailing_open = running && stream_draft.is_none();
    let history = loaded_events.into_view(cache, input.place, keep_trailing_open);
    let session = &input.selected.session;
    let queued = pending::owner_pending(
        host,
        &session.room_id,
        session_id,
        input.selected.busy,
        history.last_error.as_deref(),
    )
    .await;
    let mut transcript = history.nodes;
    if let Ok(Some(entry)) = crate::rooms::owner_dm_notice(host, &session.room_id, session_id).await {
        transcript.push(super::notice::session_engine_notice(entry.id, &entry.post.text));
    }
    transcript.extend(queued);
    let bottom_left = stage_bottom_left(host, session, input.room_runtime).await;
    let composer = ComposerData {
        field_id: format!("{COMPOSER_FIELD_PREFIX}{session_id}"),
        name: session.name.clone(),
        action_id: "rooms.post_dm",
        running,
        attachment_scope: Some(session.room_id.clone()),
        bottom_left,
        suggest: Vec::new(),
    };
    let status = match &input.selected.deferred {
        Some(wait) if session.state != SessionState::Closed => Some(quota_status(host, wait).await),
        _ => None,
    };
    let extras = StreamExtras {
        running,
        draft: stream_draft.as_deref(),
        exec_draft: exec_draft.as_ref(),
        empty_placeholder: history.empty_log.then_some("No messages yet"),
        notice: history.refresh_notice,
        status,
    };
    let main = vec![
        stream(
            format!("{SCROLL_ID_PREFIX}{session_id}"),
            transcript,
            extras,
        ),
        dock(composer, None),
    ];
    stage_body(main, input.panel)
}

async fn stage_bottom_left<H: Host + ?Sized>(
    host: &H,
    session: &dyna_room::api::SessionRecord,
    room_runtime: Option<&str>,
) -> Vec<UiNode> {
    if session.state == SessionState::Closed {
        return Vec::new();
    }
    let (profiles, (runtimes, active_runtime)) = join2(
        load_profiles(host),
        join2(load_runtimes(host), load_thread_runtime(host, &session.id)),
    )
    .await;
    vec![
        profile_picker(session, &profiles),
        runtime_picker(session, room_runtime, &runtimes, active_runtime.as_deref()),
    ]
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
    let extras = StreamExtras {
        empty_placeholder: Some("No messages yet"),
        ..StreamExtras::default()
    };
    nodes::stage(vec![
        stream(scroll_id, children, extras),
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

async fn load_thread_runtime<H: Host + ?Sized>(host: &H, session_id: &str) -> Option<String> {
    let req = nacho_contracts::runtime::GetThreadRuntimeReq {
        session_id: session_id.to_owned(),
    };
    let res: nacho_contracts::runtime::ThreadRuntimeRes =
        call_json(host, services::RUNTIMES, "get_thread_runtime", &req)
            .await
            .ok()?;
    res.assigned_runtime_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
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

#[derive(Default)]
struct StreamExtras<'a> {
    running: bool,
    draft: Option<&'a str>,
    exec_draft: Option<&'a ExecStreamDraft>,
    empty_placeholder: Option<&'static str>,
    notice: Option<UiNode>,
    status: Option<UiNode>,
}

fn stream(scroll_id: String, mut children: Vec<UiNode>, extras: StreamExtras<'_>) -> UiNode {
    let mut live_items = Vec::new();
    if let Some(exec) = extras.exec_draft {
        live_items.push(live_exec_output(exec));
    }
    if let Some(text) = extras.draft {
        live_items.push(live_draft(text));
    }
    if extras.running {
        live_items.push(running_row(
            extras.draft.is_some(),
            extras.exec_draft.is_some(),
        ));
    }
    if children.is_empty()
        && live_items.is_empty()
        && extras.notice.is_none()
        && let Some(empty) = extras.empty_placeholder
    {
        children.push(nodes::text(empty, TextSize::Sm, UiTone::Muted));
    }
    if let Some(status) = extras.status {
        live_items.push(status);
    }
    if !live_items.is_empty() {
        append_live_items(&mut children, live_items);
    }
    if let Some(notice) = extras.notice {
        children.push(notice);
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

async fn quota_status<H: Host + ?Sized>(host: &H, wait: &SessionDeferred) -> UiNode {
    let reset = match wait.retry_at_ms {
        Some(at) => format!("Resets {}", crate::ui::clock(host).await.stamp(at)),
        None => "Reset time unknown".to_owned(),
    };
    let lines = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            ..NodeStyle::default()
        },
        vec![
            nodes::text(
                format!("Waiting for {} quota", wait.provider_name),
                TextSize::Xs,
                UiTone::Muted,
            ),
            nodes::text(reset, TextSize::Xs, UiTone::Muted),
        ],
    );
    let accounts = nodes::Action::new("quota-open-accounts", UI_SERVICE, "ui.set_settings_tab")
        .label("Open Accounts")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "tab": "accounts" }))
        .build();
    let text = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            align: Some(Align::Start),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![lines, accounts],
    );
    nodes::plain_activity_row("clock", text, None, None)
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
