use dyna_ui_nodes::{self as nodes, Action, field_group};
use nacho_contracts::ui::{
    Axis, BorderSide, ButtonVariant, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::manifest::{ID, SERVICE};

use super::{ACTION_ENROLL_CANCEL, ACTION_ENROLL_SUBMIT, field_id};

struct FieldSpec {
    key: &'static str,
    label: &'static str,
    hint: Option<&'static str>,
    placeholder: &'static str,
    icon: &'static str,
}

const FIELDS: [FieldSpec; 8] = [
    FieldSpec {
        key: "slug",
        label: "Slug",
        hint: Some("Lowercase letters, digits, hyphens, or underscores"),
        placeholder: "ovh-rise5",
        icon: "terminal",
    },
    FieldSpec {
        key: "label",
        label: "Label",
        hint: None,
        placeholder: "OVH Rise 5",
        icon: "pencil",
    },
    FieldSpec {
        key: "destination",
        label: "Destination",
        hint: None,
        placeholder: "100.64.0.10 or host.tailnet.ts.net",
        icon: "globe",
    },
    FieldSpec {
        key: "port",
        label: "Port",
        hint: Some("Optional, defaults to 22"),
        placeholder: "22",
        icon: "plug",
    },
    FieldSpec {
        key: "user",
        label: "User",
        hint: None,
        placeholder: "dyna",
        icon: "user",
    },
    FieldSpec {
        key: "identity_file",
        label: "Identity file",
        hint: Some("Absolute path to the SSH private key"),
        placeholder: "/etc/dynacho/keys/id_ed25519",
        icon: "key-round",
    },
    FieldSpec {
        key: "known_hosts_file",
        label: "Known hosts file",
        hint: Some("Absolute path to the pinned known_hosts file"),
        placeholder: "/etc/dynacho/known_hosts",
        icon: "shield",
    },
    FieldSpec {
        key: "host_key_fingerprint",
        label: "Host key fingerprint",
        hint: Some("Pinned SHA256 fingerprint verified before dialing"),
        placeholder: "SHA256:...",
        icon: "lock",
    },
];

pub(super) fn enroll_panel(generation: u64, error: Option<&str>) -> UiNode {
    let mut field_ids = Vec::with_capacity(FIELDS.len());
    let mut children = Vec::with_capacity(FIELDS.len() + 3);
    children.push(nodes::text(
        "Creates an immutable enrollment ID. SSH is never dialed until you run Probe.",
        TextSize::Xs,
        UiTone::Muted,
    ));
    for spec in &FIELDS {
        let id = field_id(generation, spec.key);
        field_ids.push(id.clone());
        children.push(field_group(
            spec.label,
            spec.hint,
            input(&id, spec.placeholder, spec.icon),
            None,
        ));
    }
    if let Some(err) = error {
        children.push(nodes::text(err, TextSize::Xs, UiTone::Danger));
    }
    children.push(form_buttons(&field_ids));
    nodes::boxed(expanded_panel_style(), children)
}

fn form_buttons(fields: &[String]) -> UiNode {
    let submit = Action::new(ID, "machines-enroll-submit", SERVICE, ACTION_ENROLL_SUBMIT)
        .label("Enroll machine")
        .variant(ButtonVariant::Primary)
        .payload(json!({}))
        .fields(fields)
        .build();
    let cancel = Action::new(ID, "machines-enroll-cancel", SERVICE, ACTION_ENROLL_CANCEL)
        .label("Cancel")
        .variant(ButtonVariant::Ghost)
        .payload(json!({}))
        .build();
    nodes::row(8, vec![submit, cancel])
}

fn input(field_id: &str, placeholder: &str, icon: &str) -> UiNode {
    nodes::grow(UiNode::TextInput {
        field_id: field_id.to_owned(),
        placeholder: placeholder.to_owned(),
        value: String::new(),
        icon: Some(icon.to_owned()),
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: None,
    })
}

fn expanded_panel_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Vertical,
        gap: Some(14),
        padding_x: Some(16),
        padding_y: Some(16),
        bg: Some(SurfaceBg::Code),
        border: Some(BorderSide::Top),
        animation: Some(nodes::slide_up()),
        ..NodeStyle::default()
    }
}
