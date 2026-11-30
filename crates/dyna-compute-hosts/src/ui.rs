use dyna_compute_hosts_contracts::{COMPUTE_HOSTS, ComputeHost};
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
        hosts.iter().map(host_row).collect()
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

fn host_row(entry: &ComputeHost) -> UiNode {
    let mut children = vec![UiNode::Text {
        value: entry.label.clone(),
        tone: UiTone::Default,
        bold: true,
    }];
    for word in exceptions(entry) {
        children.push(muted(word.to_owned()));
    }
    children.push(UiNode::Spacer);
    let figures = figures(entry);
    if entry.reachable && !figures.is_empty() {
        children.push(muted(figures));
    }
    UiNode::Row { gap: 8, children }
}

fn exceptions(entry: &ComputeHost) -> Vec<&'static str> {
    let mut words = Vec::new();
    if !entry.reachable {
        words.push("down");
    }
    if !entry.agents_enabled {
        words.push("agents off");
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

fn muted(value: String) -> UiNode {
    UiNode::Text {
        value,
        tone: UiTone::Muted,
        bold: false,
    }
}
