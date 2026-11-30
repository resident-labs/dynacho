use std::collections::BTreeMap;

use dyna_compute_hosts_contracts::{COMPUTE_HOSTS, ComputeHost, HostReservation};
use nacho_contracts::topics;
use nacho_contracts::ui::{UiNode, UiSurface, UiTone};
use serde::Deserialize;
use serde_json::json;

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::ID;

const UI_SHELL: &str = "service.ui.shell";
const PROVIDER_ID: &str = "dyna.compute-hosts.home";
const SLOT_HOME_CARDS: &str = "dyna.home";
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
        vec![UiNode::Text {
            value: "No machines registered".to_owned(),
            tone: UiTone::Muted,
            bold: false,
        }]
    } else {
        hosts
            .iter()
            .map(|entry| host_row(entry, &reservations))
            .collect()
    };
    let card = UiNode::Card {
        title: Some("Machines".to_owned()),
        tone: UiTone::Default,
        children: rows,
    };
    Ok(UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: COMPUTE_HOSTS.to_owned(),
        priority: PRIORITY,
        root: card,
    })
}

fn host_row(entry: &ComputeHost, reservations: &BTreeMap<String, HostReservation>) -> UiNode {
    let boxes = reservations
        .values()
        .filter(|res| res.host_id == entry.id)
        .count();
    let mut children = vec![UiNode::Row {
        gap: 6,
        children: vec![
            UiNode::Text {
                value: entry.label.clone(),
                tone: UiTone::Default,
                bold: true,
            },
            state_badge(entry.reachable, "up", "down"),
            state_badge(entry.agents_enabled, "agents on", "agents off"),
            UiNode::Text {
                value: match boxes {
                    1 => "1 box".to_owned(),
                    n => format!("{n} boxes"),
                },
                tone: UiTone::Muted,
                bold: false,
            },
        ],
    }];
    if entry.cpu_milli_total > 0 {
        children.push(reserved_bar(
            "CPU reserved",
            entry.cpu_milli_free.into(),
            entry.cpu_milli_total.into(),
        ));
    }
    if entry.memory_mb_total > 0 {
        children.push(reserved_bar(
            "Memory reserved",
            entry.memory_mb_free,
            entry.memory_mb_total,
        ));
    }
    UiNode::Column { gap: 4, children }
}

fn state_badge(on: bool, on_label: &str, off_label: &str) -> UiNode {
    let (label, tone) = if on {
        (on_label, UiTone::Success)
    } else {
        (off_label, UiTone::Danger)
    };
    UiNode::Badge {
        label: label.to_owned(),
        tone,
    }
}

fn reserved_bar(label: &str, free: u64, total: u64) -> UiNode {
    let reserved = total.saturating_sub(free);
    UiNode::Progress {
        value: u32::try_from(reserved).unwrap_or(u32::MAX),
        max: u32::try_from(total).unwrap_or(u32::MAX),
        label: Some(label.to_owned()),
    }
}
