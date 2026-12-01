use dyna_compute_hosts_contracts::{COMPUTE_HOSTS, ComputeHost};
use nacho_contracts::topics;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiSurface, UiTone,
};
use serde::Deserialize;
use serde_json::json;

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::ID;

const UI_SHELL: &str = "service.ui.shell";
const PROVIDER_ID: &str = "dyna.compute-hosts.home";
const SLOT_HOME_CARDS: &str = "home_cards";
const PRIORITY: i32 = 10;

#[derive(Deserialize)]
pub(crate) struct RenderSlotReq {
    slot: String,
}

pub(crate) async fn register_provider<H: Host>(host: &H) {
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": COMPUTE_HOSTS,
        "slot": SLOT_HOME_CARDS,
        "priority": PRIORITY,
    });
    let _ = host
        .call(UI_SHELL, "register_slot_provider", provider)
        .await;
}

pub(crate) async fn unregister_provider<H: Host>(host: &H) {
    let _ = host
        .call(UI_SHELL, "unregister_plugin", json!({ "plugin_id": ID }))
        .await;
}

pub(crate) async fn emit_updated<H: Host>(host: &H) {
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "compute_hosts", "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn render_ui<H: Host>(
    host: &H,
    req: RenderSlotReq,
) -> Result<UiSurface, HostError> {
    if req.slot != SLOT_HOME_CARDS {
        return Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.compute-hosts",
        ));
    }
    let reservations = api::live_reservations(host).await?;
    let hosts = api::effective_hosts(host, &reservations).await?;
    let rows = if hosts.is_empty() {
        vec![row(
            icon_tile(false),
            "No machines registered",
            "Machines appear here once a host is added.".to_owned(),
            None,
        )]
    } else {
        hosts.iter().map(host_row).collect()
    };
    let card = group("MACHINES", rows);
    Ok(UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: COMPUTE_HOSTS.to_owned(),
        priority: PRIORITY,
        root: card,
    })
}

fn host_row(entry: &ComputeHost) -> UiNode {
    let mut parts: Vec<String> = exceptions(entry).into_iter().map(str::to_owned).collect();
    let figures = figures(entry);
    if entry.reachable && !figures.is_empty() {
        parts.push(figures);
    }
    let subtitle = parts.join(" · ");
    let tone = if !entry.reachable {
        UiTone::Danger
    } else if entry.agents_enabled {
        UiTone::Success
    } else {
        UiTone::Muted
    };
    row(
        icon_tile(entry.reachable),
        &entry.label,
        subtitle,
        Some(tone),
    )
}

fn row(tile: UiNode, title: &str, subtitle: String, status: Option<UiTone>) -> UiNode {
    let mut info = vec![text(title.to_owned(), TextSize::Sm, UiTone::Default, true)];
    if !subtitle.is_empty() {
        info.push(text(subtitle, TextSize::Xs, UiTone::Muted, false));
    }
    let mut children = vec![
        tile,
        UiNode::Box {
            style: NodeStyle {
                axis: Axis::Vertical,
                gap: Some(2),
                flex_grow: Some(1),
                ..NodeStyle::default()
            },
            children: info,
        },
    ];
    children.extend(status.map(|tone| UiNode::StatusDot {
        tone,
        size: Some(6),
    }));
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        children,
    }
}

fn icon_tile(live: bool) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            width: Some(32),
            height: Some(32),
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        children: vec![UiNode::Icon {
            name: "server".to_owned(),
            size: Some(15),
            tone: if live { UiTone::Default } else { UiTone::Muted },
            color: None,
        }],
    }
}

fn group(heading: &str, items: Vec<UiNode>) -> UiNode {
    let mut rows = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(item);
    }
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            ..NodeStyle::default()
        },
        children: vec![
            text(heading.to_owned(), TextSize::Xs, UiTone::Muted, true),
            UiNode::Box {
                style: NodeStyle {
                    axis: Axis::Vertical,
                    radius: Some(12),
                    bg: Some(SurfaceBg::Card),
                    border: Some(BorderSide::All),
                    ..NodeStyle::default()
                },
                children: rows,
            },
        ],
    }
}

fn text(value: String, size: TextSize, tone: UiTone, bold: bool) -> UiNode {
    UiNode::RichText {
        value,
        size,
        tone,
        bold,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    }
}

fn exceptions(entry: &ComputeHost) -> Vec<&'static str> {
    let mut words = Vec::new();
    if !entry.reachable {
        words.push("Down");
    }
    if !entry.agents_enabled {
        words.push("Agents off");
    }
    words
}

fn figures(entry: &ComputeHost) -> String {
    let cpu = reserved_percent(entry.cpu_milli_free.into(), entry.cpu_milli_total.into())
        .map(|percent| format!("CPU {percent}%"));
    let memory = reserved_percent(entry.memory_mb_free, entry.memory_mb_total)
        .map(|percent| format!("Mem {percent}%"));
    let joined = [cpu, memory]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    if joined.is_empty() {
        joined
    } else {
        format!("{joined} reserved")
    }
}

pub(crate) fn reserved_percent(free: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let reserved = total.saturating_sub(free);
    Some((reserved * 100 + total / 2) / total)
}
