use dyna_ui_nodes::{self as nodes, Action, group, group_heading, icon_tile};
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, TextSize, UiActionRes, UiNode, UiSurface,
    UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{emit_updated, load_config};
use crate::cluster::{self, ClusterNodeStats, ClusterSnapshot, NodeRole};
use crate::host::{Host, HostError, call_void, encode};
use crate::manifest::{ID, SERVICE, UI_SHELL};

pub(crate) const SLOT_HOME: &str = "home_cards";
pub(crate) const HOME_PROVIDER_ID: &str = "dyna.runtime-incus.home-card";
pub(crate) const HOME_PRIORITY: i32 = 30;
pub(crate) const ACTION_REFRESH_CLUSTER: &str = "refresh_cluster";

const BYTES_PER_MIB: u64 = 1024 * 1024;
const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;
const TWO_GIB: u64 = 2 * BYTES_PER_GIB;

#[derive(Debug, Deserialize)]
pub(crate) struct RenderSlotReq {
    pub slot: String,
}

pub(crate) async fn register<H: Host>(host: &H) {
    let provider = json!({
        "id": HOME_PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT_HOME,
        "priority": HOME_PRIORITY,
    });
    let _ = call_void(host, UI_SHELL, "register_slot_provider", &provider).await;
}

pub(crate) async fn unregister<H: Host>(host: &H) {
    let _ = call_void(
        host,
        UI_SHELL,
        "unregister_plugin",
        &json!({ "plugin_id": ID }),
    )
    .await;
}

pub(crate) async fn render_ui<H: Host>(
    host: &H,
    req: RenderSlotReq,
) -> Result<Value, HostError> {
    if req.slot != SLOT_HOME {
        return Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.runtime-incus",
        ));
    }
    let config = load_config(host).await?;
    if !config.is_configured() {
        return Err(HostError::new(
            "unconfigured",
            "Incus runtime is not configured",
        ));
    }
    let snapshot = cluster::load_snapshot(host).await?;
    encode(&surface(snapshot.as_ref()))
}

pub(crate) async fn refresh_cluster_action<H: Host>(host: &H) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    if !config.is_configured() {
        return encode(&UiActionRes {
            ok: false,
            message: Some("Configure Incus before refreshing cluster stats.".to_owned()),
            data: Value::Null,
        });
    }
    match cluster::fetch_snapshot(host, &config).await {
        Ok(snapshot) => {
            let online = snapshot.online_nodes;
            let running = snapshot.running_instances;
            cluster::save_snapshot(host, &snapshot).await?;
            emit_updated(host).await?;
            encode(&UiActionRes {
                ok: true,
                message: Some(format!(
                    "Refreshed Incus cluster ({} online, {running} running)",
                    node_count_label(online)
                )),
                data: json!({
                    "online_nodes": online,
                    "running_instances": running,
                }),
            })
        }
        Err(err) => {
            let mut fallback = cluster::load_snapshot(host).await?.unwrap_or_default();
            fallback.error = Some(err.message.clone());
            let _ = cluster::save_snapshot(host, &fallback).await;
            let _ = emit_updated(host).await;
            encode(&UiActionRes {
                ok: false,
                message: Some(err.message),
                data: Value::Null,
            })
        }
    }
}

pub(crate) fn surface(snapshot: Option<&ClusterSnapshot>) -> UiSurface {
    let heading = group_heading("INCUS CLUSTER");
    let rows = match snapshot {
        Some(snap) if !snap.nodes.is_empty() || snap.error.is_some() => {
            let mut items = Vec::with_capacity(snap.nodes.len() + 1);
            items.push(summary_row(snap));
            items.extend(snap.nodes.iter().map(node_row));
            items
        }
        _ => vec![empty_row()],
    };
    UiSurface {
        id: HOME_PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: HOME_PRIORITY,
        root: group(heading, rows),
    }
}

fn refresh_button() -> UiNode {
    Action::new(
        ID,
        "dyna.runtime-incus.refresh-cluster",
        SERVICE,
        ACTION_REFRESH_CLUSTER,
    )
    .icon("refresh-cw")
    .label("Refresh")
    .variant(ButtonVariant::Secondary)
    .payload(json!({}))
    .build()
}

fn empty_row() -> UiNode {
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Cluster stats not loaded yet", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Refresh to query Incus cluster members and running containers.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        vec![icon_tile("server", true), info, refresh_button()],
    )
}

fn summary_row(snapshot: &ClusterSnapshot) -> UiNode {
    let headline = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![
            UiNode::StatusDot {
                tone: summary_tone(snapshot),
                size: Some(7),
            },
            nodes::bold(summary_label(snapshot), TextSize::Sm, UiTone::Default),
        ],
    );
    let mut left_items = vec![headline];
    if let Some(error) = &snapshot.error {
        left_items.push(nodes::text(error.as_str(), TextSize::Xs, UiTone::Warning));
    }
    let left = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(3),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        left_items,
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(12),
            ..NodeStyle::default()
        },
        vec![left, refresh_button()],
    )
}

fn node_header_row(node: &ClusterNodeStats) -> UiNode {
    let identity = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![
            UiNode::StatusDot {
                tone: node_status_tone(node),
                size: Some(7),
            },
            nodes::bold(node.name.as_str(), TextSize::Sm, UiTone::Default),
            nodes::badge(node.role.label(), role_tone(node.role)),
        ],
    );
    let containers = UiNode::RichText {
        value: container_count_label(node.active_containers),
        size: TextSize::Xs,
        tone: UiTone::Muted,
        bold: false,
        mono: true,
        color: None,
        size_px: None,
        weight: None,
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![identity, containers],
    )
}

fn node_row(node: &ClusterNodeStats) -> UiNode {
    let meta_tone = if node.is_online() {
        UiTone::Muted
    } else {
        node_status_tone(node)
    };
    let mut children = vec![nodes::column(
        3,
        vec![
            node_header_row(node),
            nodes::text(node_meta_label(node), TextSize::Xs, meta_tone),
        ],
    )];
    if node.memory_total_bytes > 0 {
        children.push(ram_progress_node(
            node.memory_used_bytes,
            node.memory_total_bytes,
        ));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        children,
    )
}

fn ram_progress_node(used_bytes: u64, total_bytes: u64) -> UiNode {
    let (unit, label) = if total_bytes >= TWO_GIB {
        (BYTES_PER_GIB, "RAM (GiB)")
    } else {
        (BYTES_PER_MIB, "RAM (MiB)")
    };
    let max = rounded_units(total_bytes, unit).max(1);
    let value = rounded_units(used_bytes, unit).min(max);
    UiNode::Progress {
        value,
        max,
        label: Some(label.to_owned()),
    }
}

fn rounded_units(bytes: u64, unit: u64) -> u32 {
    let rounded = bytes.saturating_add(unit / 2) / unit;
    u32::try_from(rounded).unwrap_or(u32::MAX)
}

fn summary_label(snapshot: &ClusterSnapshot) -> String {
    format!(
        "{} online · {} running",
        node_count_label(snapshot.online_nodes),
        snapshot.running_instances
    )
}

fn node_count_label(count: u32) -> String {
    if count == 1 {
        "1 node".to_owned()
    } else {
        format!("{count} nodes")
    }
}

fn container_count_label(count: u32) -> String {
    if count == 1 {
        "1 container".to_owned()
    } else {
        format!("{count} containers")
    }
}

fn node_meta_label(node: &ClusterNodeStats) -> String {
    if !node.is_online() {
        let msg = node.message.trim();
        let status = if node.status.trim().is_empty() {
            "Offline"
        } else {
            node.status.trim()
        };
        return if msg.is_empty() {
            status.to_owned()
        } else {
            format!("{status} · {msg}")
        };
    }
    let cores = match node.cpu_cores {
        0 => String::new(),
        1 => "1 CPU core".to_owned(),
        n => format!("{n} CPU cores"),
    };
    let arch = node.architecture.trim();
    match (cores.is_empty(), arch.is_empty()) {
        (false, false) => format!("{cores} · {arch}"),
        (false, true) => cores,
        (true, false) => arch.to_owned(),
        (true, true) => "Online".to_owned(),
    }
}

fn summary_tone(snapshot: &ClusterSnapshot) -> UiTone {
    if snapshot.nodes.is_empty() {
        return if snapshot.error.is_some() {
            UiTone::Danger
        } else {
            UiTone::Muted
        };
    }
    let total = u32::try_from(snapshot.nodes.len()).unwrap_or(u32::MAX);
    if snapshot.online_nodes == 0 {
        UiTone::Danger
    } else if snapshot.online_nodes < total || snapshot.error.is_some() {
        UiTone::Warning
    } else {
        UiTone::Success
    }
}

fn node_status_tone(node: &ClusterNodeStats) -> UiTone {
    match node.status.trim().to_ascii_lowercase().as_str() {
        "online" => UiTone::Success,
        "evacuating" | "evacuated" | "blocked" => UiTone::Warning,
        _ => UiTone::Danger,
    }
}

fn role_tone(role: NodeRole) -> UiTone {
    match role {
        NodeRole::Leader => UiTone::Accent,
        NodeRole::Database => UiTone::Default,
        NodeRole::Standby | NodeRole::Member => UiTone::Muted,
    }
}
