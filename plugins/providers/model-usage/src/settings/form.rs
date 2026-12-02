use dyna_ui_nodes::{self as nodes, Action, field_group};
use nacho_contracts::ui::{
    Axis, BorderSide, ButtonVariant, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::manifest::{ID, SERVICE};
use crate::model::UsageProviderKind;

use super::{ACTION_ADD_CANCEL, ACTION_ADD_SUBMIT, field_id};

pub(super) struct FormSpec {
    pub intro: &'static str,
    pub secret_label: &'static str,
    pub secret_placeholder: &'static str,
    pub secret_optional: bool,
    pub endpoint: Option<(&'static str, &'static str, bool)>,
    pub show_workspace: bool,
}

fn spec_for(kind: UsageProviderKind) -> FormSpec {
    match kind {
        UsageProviderKind::MistralVibe => FormSpec {
            intro: "Polls /billing/budget and /billing/subscription with a Mistral API key.",
            secret_label: "API key",
            secret_placeholder: "Paste Mistral API key",
            secret_optional: false,
            endpoint: Some(("API base URL", "https://api.mistral.ai/v1", true)),
            show_workspace: false,
        },
        UsageProviderKind::Grok => FormSpec {
            intro: "Reads Grok credit usage periods with a bearer token.",
            secret_label: "Bearer token",
            secret_placeholder: "Paste Grok token",
            secret_optional: false,
            endpoint: Some((
                "Endpoint URL",
                "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
                true,
            )),
            show_workspace: false,
        },
        UsageProviderKind::Cursor => FormSpec {
            intro: "Reads Cursor billing cycle usage with an access token or API key.",
            secret_label: "Token or API key",
            secret_placeholder: "Paste Cursor token",
            secret_optional: false,
            endpoint: Some(("API endpoint", "https://api2.cursor.sh", true)),
            show_workspace: false,
        },
        UsageProviderKind::CliProxy => FormSpec {
            intro: "Queries a CLIProxyAPI hub for Codex, Claude, and Grok usage.",
            secret_label: "Management key",
            secret_placeholder: "Paste management key",
            secret_optional: false,
            endpoint: Some(("Hub URL", "http://127.0.0.1:8317", false)),
            show_workspace: false,
        },
        UsageProviderKind::Http => FormSpec {
            intro: "Fetches a v1 JSON quota feed from a custom HTTP endpoint.",
            secret_label: "Bearer token",
            secret_placeholder: "Optional bearer token",
            secret_optional: true,
            endpoint: Some(("Quota URL", "https://example.com/quota.json", false)),
            show_workspace: false,
        },
        other => provider_spec(other),
    }
}

fn provider_spec(kind: UsageProviderKind) -> FormSpec {
    match kind {
        UsageProviderKind::Codex => FormSpec {
            intro: "Track a standalone Codex token outside Settings > Accounts.",
            secret_label: "Access token",
            secret_placeholder: "Paste Codex access token",
            secret_optional: false,
            endpoint: None,
            show_workspace: true,
        },
        UsageProviderKind::Claude => FormSpec {
            intro: "Track a standalone Claude OAuth token outside Settings > Accounts.",
            secret_label: "OAuth token",
            secret_placeholder: "Paste Claude OAuth token",
            secret_optional: false,
            endpoint: None,
            show_workspace: false,
        },
        _ => FormSpec {
            intro: "Track a standalone OpenCode Go API key outside Settings > Accounts.",
            secret_label: "API key",
            secret_placeholder: "Paste OpenCode Go API key",
            secret_optional: false,
            endpoint: None,
            show_workspace: false,
        },
    }
}

pub(super) fn add_panel(
    kind: UsageProviderKind,
    generation: u64,
    error: Option<&str>,
) -> UiNode {
    let spec = spec_for(kind);
    let label_id = field_id(generation, "label");
    let secret_id = field_id(generation, "secret");
    let mut fields = vec![label_id.clone(), secret_id.clone()];
    let mut children = vec![
        nodes::text(spec.intro, TextSize::Xs, UiTone::Muted),
        field_group(
            "Label",
            Some("Optional"),
            input(&label_id, kind.display_name(), "pencil", false),
            None,
        ),
    ];
    if let Some((ep_label, ep_placeholder, optional)) = spec.endpoint {
        let ep_id = field_id(generation, "endpoint");
        fields.push(ep_id.clone());
        children.push(field_group(
            ep_label,
            optional.then_some("Optional"),
            input(&ep_id, ep_placeholder, "globe", false),
            None,
        ));
    }
    children.push(field_group(
        spec.secret_label,
        spec.secret_optional.then_some("Optional"),
        input(&secret_id, spec.secret_placeholder, "key-round", true),
        None,
    ));
    if spec.show_workspace {
        let ws_id = field_id(generation, "workspace_id");
        fields.push(ws_id.clone());
        children.push(field_group(
            "Workspace ID",
            Some("Optional"),
            input(&ws_id, "ChatGPT workspace ID", "building", false),
            None,
        ));
    }
    if let Some(err) = error {
        children.push(nodes::text(err, TextSize::Xs, UiTone::Danger));
    }
    children.push(form_buttons(&fields));
    nodes::boxed(expanded_panel_style(), children)
}

fn form_buttons(fields: &[String]) -> UiNode {
    let submit = Action::new(ID, "usage-add-submit", SERVICE, ACTION_ADD_SUBMIT)
        .label("Add source")
        .variant(ButtonVariant::Primary)
        .payload(json!({}))
        .fields(fields)
        .build();
    let cancel = Action::new(ID, "usage-add-cancel", SERVICE, ACTION_ADD_CANCEL)
        .label("Cancel")
        .variant(ButtonVariant::Ghost)
        .payload(json!({}))
        .build();
    nodes::row(8, vec![submit, cancel])
}

fn input(field_id: &str, placeholder: &str, icon: &str, masked: bool) -> UiNode {
    nodes::grow(UiNode::TextInput {
        field_id: field_id.to_owned(),
        placeholder: placeholder.to_owned(),
        value: String::new(),
        icon: Some(icon.to_owned()),
        shortcut_hint: None,
        masked,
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
