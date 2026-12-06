use dyna_machines_contracts::{MachineProbe, MachineState, MachineView};
use dyna_ui_nodes::{
    self as nodes, Action, Dropdown, MenuItem, group, group_heading, icon_tile, section_title,
};
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::manifest::{ID, SERVICE};
use crate::validate::host_key_fingerprint;

use super::{
    ACTION_ENROLL_OPEN, ACTION_PROBE, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP,
    ACTION_SET_STATE, UiState, form,
};

pub(super) fn machines_section(machines: &[MachineView], state: &UiState) -> UiNode {
    let heading = if machines.is_empty() {
        "MACHINES".to_owned()
    } else {
        format!("MACHINES · {}", machines.len())
    };
    let rows = if machines.is_empty() {
        vec![empty_row()]
    } else {
        machines.iter().map(|m| machine_row(m, state)).collect()
    };
    let mut children = vec![
        section_title(
            "Machines",
            "Enroll pinned-key SSH targets, control availability, and run on-demand health probes.",
        ),
        group(group_heading(&heading), rows),
        enroll_group(state),
    ];
    if !state.enrolling {
        if let Some(error) = &state.error {
            children.push(nodes::text(error.as_str(), TextSize::Xs, UiTone::Danger));
        } else if let Some(notice) = &state.notice {
            children.push(nodes::text(notice.as_str(), TextSize::Xs, UiTone::Muted));
        }
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(18),
            ..NodeStyle::default()
        },
        children,
    )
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
            nodes::bold("No machines enrolled", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Enroll an SSH target below to track its availability and run on-demand probes",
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
        vec![icon_tile("server", true), info],
    )
}

fn machine_row(view: &MachineView, state: &UiState) -> UiNode {
    let rec = &view.record;
    let (badge_label, badge_tone) = state_badge(rec.state);
    let title = nodes::row(
        8,
        vec![
            nodes::bold(rec.label.as_str(), TextSize::Sm, UiTone::Default),
            nodes::text(rec.slug.as_str(), TextSize::Xs, UiTone::Muted),
            nodes::badge(badge_label, badge_tone),
        ],
    );
    let fingerprint = host_key_fingerprint(&rec.exec_ssh.host_key);
    let peer = format!(
        "{}@{}:{} · {}",
        rec.exec_ssh.user,
        rec.exec_ssh.destination,
        rec.exec_ssh.port,
        short_fingerprint(&fingerprint),
    );
    let (probe_text, probe_tone) = probe_summary(view.probe.as_ref());
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            title,
            nodes::text(peer, TextSize::Xs, UiTone::Muted),
            nodes::text(probe_text, TextSize::Xs, probe_tone),
        ],
    );
    let controls = machine_controls(view, state);
    let muted = rec.state == MachineState::Disabled;
    let left = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(12),
            ..NodeStyle::default()
        },
        vec![icon_tile("server", muted), info],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        vec![nodes::row(12, vec![left, UiNode::Spacer, controls])],
    )
}

fn machine_controls(view: &MachineView, state: &UiState) -> UiNode {
    let id = view.record.enrollment_id.as_str();
    if state.removing_id.as_deref() == Some(id) {
        return controls_box(vec![
            Action::new(ID, &format!("machine-keep-{id}"), SERVICE, ACTION_REMOVE_KEEP)
                .label("Keep")
                .variant(ButtonVariant::Ghost)
                .payload(json!({}))
                .build(),
            Action::new(ID, &format!("machine-rm-{id}"), SERVICE, ACTION_REMOVE)
                .icon("trash")
                .label("Remove")
                .variant(ButtonVariant::Danger)
                .payload(json!({ "enrollment_id": id }))
                .build(),
        ]);
    }
    let mut items = Vec::new();
    if view.record.state == MachineState::Active {
        items.push(
            Action::new(ID, &format!("machine-probe-{id}"), SERVICE, ACTION_PROBE)
                .icon("refresh-cw")
                .label("Probe")
                .variant(ButtonVariant::Secondary)
                .payload(json!({ "enrollment_id": id }))
                .build(),
        );
    }
    items.push(state_dropdown(id, view.record.state));
    items.push(
        Action::new(ID, &format!("machine-rm-ask-{id}"), SERVICE, ACTION_REMOVE_ASK)
            .icon("trash")
            .tooltip("Remove machine")
            .variant(ButtonVariant::CompactIcon)
            .payload(json!({ "enrollment_id": id }))
            .build(),
    );
    controls_box(items)
}

fn controls_box(items: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(8),
            ..NodeStyle::default()
        },
        items,
    )
}

fn state_dropdown(enrollment_id: &str, current: MachineState) -> UiNode {
    let options = [
        (MachineState::Active, "Active", "Accepts new work and probes"),
        (MachineState::Draining, "Draining", "Existing work only; refuses probes"),
        (MachineState::Disabled, "Disabled", "Refuses new work and probes"),
    ];
    let items = options
        .into_iter()
        .map(|(st, label, subtitle)| {
            let mut item = MenuItem::new(
                format!("state-{enrollment_id}-{st:?}").to_ascii_lowercase(),
                label,
                ID,
                SERVICE,
                ACTION_SET_STATE,
            )
            .subtitle(subtitle)
            .payload(json!({ "enrollment_id": enrollment_id, "state": st }))
            .build();
            item.active = st == current;
            item
        })
        .collect();
    Dropdown::new(
        &format!("machine-state-{enrollment_id}"),
        state_badge(current).0,
    )
    .items(items)
    .build()
}

fn enroll_group(state: &UiState) -> UiNode {
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Enroll machine", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Register a pinned-key SSH target without dialing on save",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    let (hint, chevron) = if state.enrolling {
        ("Cancel", "chevron-down")
    } else {
        ("Add", "chevron-right")
    };
    let right = nodes::row(
        8,
        vec![
            nodes::text(hint, TextSize::Xs, UiTone::Muted),
            nodes::icon(chevron, 14, UiTone::Muted),
        ],
    );
    let header = UiNode::Clickable {
        id: "machines-enroll-toggle".to_owned(),
        style: row_style(),
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_ENROLL_OPEN.to_owned(),
        payload: json!({}),
        children: vec![nodes::row(12, vec![icon_tile("plus", true), info]), right],
        context_menu: Vec::new(),
    };
    let row = if state.enrolling {
        nodes::column(
            0,
            vec![header, form::enroll_panel(state.generation, state.error.as_deref())],
        )
    } else {
        header
    };
    group(group_heading("ENROLL MACHINE"), vec![row])
}

fn state_badge(state: MachineState) -> (&'static str, UiTone) {
    match state {
        MachineState::Active => ("Active", UiTone::Success),
        MachineState::Draining => ("Draining", UiTone::Warning),
        MachineState::Disabled => ("Disabled", UiTone::Muted),
    }
}

fn probe_summary(probe: Option<&MachineProbe>) -> (String, UiTone) {
    let Some(probe) = probe else {
        return ("Not probed yet".to_owned(), UiTone::Muted);
    };
    if !probe.reachable {
        let text = match probe.detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(detail) => format!("Unreachable · {}", truncate(detail, 96)),
            None => "Unreachable".to_owned(),
        };
        return (text, UiTone::Warning);
    }
    let mut parts = Vec::new();
    if probe.os != "unknown" {
        parts.push(probe.os.clone());
    }
    if probe.arch != "unknown" {
        parts.push(probe.arch.clone());
    }
    if let Some(cpus) = probe.cpu_count {
        parts.push(format!("{cpus} CPU"));
    }
    if let Some(total) = probe.memory_mb_total {
        parts.push(format_memory(probe.memory_mb_free, total));
    }
    if parts.is_empty() {
        ("Reachable".to_owned(), UiTone::Muted)
    } else {
        (parts.join(" · "), UiTone::Muted)
    }
}

fn format_memory(free: Option<u64>, total: u64) -> String {
    if total >= 1024 {
        let total_gb = format_gb_value(total);
        match free {
            Some(free_mb) => format!("{}/{total_gb} GB free", format_gb_value(free_mb)),
            None => format!("{total_gb} GB RAM"),
        }
    } else {
        match free {
            Some(free_mb) => format!("{free_mb}/{total} MB free"),
            None => format!("{total} MB RAM"),
        }
    }
}

fn format_gb_value(mb: u64) -> String {
    let tenths = (mb.saturating_mul(10).saturating_add(512)) / 1024;
    let whole = tenths / 10;
    let frac = tenths % 10;
    if frac == 0 {
        format!("{whole}")
    } else {
        format!("{whole}.{frac}")
    }
}

fn short_fingerprint(fp: &str) -> String {
    if fp.chars().count() <= 24 {
        return fp.to_owned();
    }
    let head: String = fp.chars().take(17).collect();
    let tail: String = fp
        .chars()
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}…{tail}")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn row_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        gap: Some(12),
        padding_x: Some(16),
        padding_y: Some(13),
        ..NodeStyle::default()
    }
}
