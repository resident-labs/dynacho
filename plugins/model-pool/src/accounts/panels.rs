use dyna_accounts_contracts::SignInStep;
use dyna_ui_nodes::{self as nodes, Action, field_group};
use nacho_contracts::ui::{Align, Axis, ButtonVariant, NodeStyle, TextSize, UiNode, UiTone};
use serde_json::json;

use super::providers::expanded_panel_style;
use super::{ACTION_SIGNIN_CANCEL, ACTION_SIGNIN_FINISH, ACTION_SIGNIN_START, SourcePending};
use crate::{PLUGIN_ID as ID, SERVICE_NAME as SERVICE};

pub(crate) fn input_field(attempt_id: &str) -> String {
    format!("dyna_accounts.{attempt_id}.input")
}

pub(crate) fn label_field(attempt_id: &str) -> String {
    format!("dyna_accounts.{attempt_id}.label")
}

pub(super) fn signin_panel(pending: &SourcePending, error: Option<&str>) -> UiNode {
    let signin = &pending.signin;
    let naming = signin.reconnect_account_id.is_none();
    let mut children = match &signin.step {
        SignInStep::OAuthLink {
            auth_url,
            instructions,
            placeholder,
        } => oauth_link(&signin.attempt_id, auth_url, instructions, placeholder),
        SignInStep::ApiKey {
            instructions,
            placeholder,
            label_placeholder,
        } => {
            let label = naming.then_some(label_placeholder.as_str());
            api_key(&signin.attempt_id, instructions, placeholder, label)
        }
        SignInStep::BrowserPoll {
            auth_url,
            instructions,
        } => browser_poll(&signin.attempt_id, auth_url, instructions, naming),
        SignInStep::Installing {
            title,
            status,
            error,
        } => installing(pending, title, status, error.as_deref()),
    };
    if let Some(error) = error {
        children.push(nodes::text(error, TextSize::Xs, UiTone::Danger));
    }
    nodes::boxed(expanded_panel_style(), children)
}

fn input(field_id: &str, placeholder: &str, icon: &str, masked: bool, submits: bool) -> UiNode {
    nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: field_id.to_owned(),
            placeholder: placeholder.to_owned(),
            value: String::new(),
            icon: Some(icon.to_owned()),
            shortcut_hint: None,
            masked,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: submits.then(|| ACTION_SIGNIN_FINISH.to_owned()),
        }],
    )
}

fn finish(label: &str, fields: &[String]) -> UiNode {
    Action::new(ID, "signin-finish", SERVICE, ACTION_SIGNIN_FINISH)
        .label(label)
        .variant(ButtonVariant::Primary)
        .payload(json!({}))
        .fields(fields)
        .build()
}

fn instructions_with_link(instructions: &str, auth_url: &str) -> UiNode {
    let copy = Action::new(ID, "signin-copy-link", "client.clipboard", "copy")
        .icon("copy")
        .label("Copy sign-in link")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "text": auth_url }))
        .build();
    nodes::column(
        10,
        vec![
            nodes::text(instructions, TextSize::Xs, UiTone::Muted),
            nodes::row(8, vec![copy]),
        ],
    )
}

fn oauth_link(
    attempt_id: &str,
    auth_url: &str,
    instructions: &str,
    placeholder: &str,
) -> Vec<UiNode> {
    let field = input_field(attempt_id);
    let paste = input(&field, placeholder, "key-round", false, true);
    vec![
        instructions_with_link(instructions, auth_url),
        field_group(
            "Address or code",
            None,
            nodes::row(8, vec![paste, finish("Finish", &[field])]),
            None,
        ),
    ]
}

fn api_key(
    attempt_id: &str,
    instructions: &str,
    placeholder: &str,
    label_placeholder: Option<&str>,
) -> Vec<UiNode> {
    let key = input_field(attempt_id);
    let mut children = vec![nodes::text(instructions, TextSize::Xs, UiTone::Muted)];
    let Some(label_placeholder) = label_placeholder else {
        let field = input(&key, placeholder, "key-round", true, true);
        let replace = finish("Replace key", std::slice::from_ref(&key));
        children.push(field_group(
            "API key",
            None,
            nodes::row(8, vec![field, replace]),
            None,
        ));
        return children;
    };
    let label = label_field(attempt_id);
    let key_input = input(&key, placeholder, "key-round", true, false);
    let label_input = input(&label, label_placeholder, "tag", false, false);
    let add = finish("Add", &[key.clone(), label.clone()]);
    children.push(field_group("API key", None, key_input, None));
    children.push(field_group(
        "Label",
        Some("Optional"),
        nodes::row(8, vec![label_input, add]),
        None,
    ));
    children
}

fn browser_poll(attempt_id: &str, auth_url: &str, instructions: &str, naming: bool) -> Vec<UiNode> {
    let label = label_field(attempt_id);
    let mut children = vec![instructions_with_link(instructions, auth_url)];
    let fields = if naming {
        children.push(field_group(
            "Label",
            Some("Optional"),
            input(&label, "Name this account", "tag", false, false),
            None,
        ));
        vec![label]
    } else {
        Vec::new()
    };
    let cancel = cancel_button();
    children.push(nodes::row(
        8,
        vec![finish("I've signed in", &fields), cancel],
    ));
    children
}

fn cancel_button() -> UiNode {
    Action::new(ID, "signin-cancel", SERVICE, ACTION_SIGNIN_CANCEL)
        .label("Cancel")
        .variant(ButtonVariant::Ghost)
        .payload(json!({}))
        .build()
}

fn installing(
    pending: &SourcePending,
    title: &str,
    status: &str,
    step_error: Option<&str>,
) -> Vec<UiNode> {
    if let Some(message) = step_error {
        let retry_payload = match &pending.signin.reconnect_account_id {
            Some(account_id) => json!({
                "service": &pending.service,
                "provider_id": &pending.signin.provider_id,
                "reconnect_account_id": account_id,
            }),
            None => json!({
                "service": &pending.service,
                "provider_id": &pending.signin.provider_id,
            }),
        };
        let retry = Action::new(ID, "signin-retry", SERVICE, ACTION_SIGNIN_START)
            .icon("rotate-ccw")
            .label("Try again")
            .variant(ButtonVariant::Primary)
            .payload(retry_payload)
            .build();
        return vec![
            nodes::bold(title, TextSize::Sm, UiTone::Default),
            nodes::text(message, TextSize::Xs, UiTone::Danger),
            nodes::row(8, vec![retry, cancel_button()]),
        ];
    }
    let header = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![
            UiNode::StatusDot {
                tone: UiTone::Muted,
                size: Some(6),
            },
            nodes::bold(title, TextSize::Sm, UiTone::Default),
        ],
    );
    vec![
        header,
        nodes::text(status, TextSize::Xs, UiTone::Muted),
        nodes::row(8, vec![cancel_button()]),
    ]
}
