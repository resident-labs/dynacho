use dyna_ui_nodes::{
    Action, badge, bold, boxed, column, group, group_heading, icon_tile, justify_row, row,
    section_title, slide_up, text,
};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::{Value, json};
use url::Url;

use super::time::{WARN_BEFORE_END, ago, left};
use super::{
    ACTION_APPROVE, ACTION_CANCEL, ACTION_DENY, ACTION_KEEP, ACTION_REQUIRE_APPROVAL,
    ACTION_REVOKE_DEVICE, ACTION_REVOKE_DEVICE_ASK, ACTION_REVOKE_SESSION,
    ACTION_REVOKE_SESSION_ASK, ACTION_START, ACTION_UNLINK, ACTION_UNLINK_ASK, Confirm, Data,
    UiState,
};
use crate::crypto::device_verification_code;
use crate::manifest::{ID, SERVICE};
use crate::models::{
    LinkAttemptState, PendingApproval, ReportedEndpoint, SessionSummary, StatusRes, TrustedDevice,
};

struct Row {
    icon: &'static str,
    muted_icon: bool,
    title: String,
    badge: Option<(String, UiTone)>,
    lines: Vec<UiNode>,
    trailing: Vec<UiNode>,
}

pub(crate) fn section(ui: &UiState, data: &Data) -> UiNode {
    let mut children = vec![section_title(
        "Sharing & access",
        "The ways into this machine, and who can sign in to it through Resident Labs Connect.",
    )];
    if let Some(problem) = &ui.problem {
        children.push(text(problem.as_str(), TextSize::Xs, UiTone::Danger));
    }
    if let Some(notice) = &ui.notice {
        children.push(text(notice.as_str(), TextSize::Xs, UiTone::Success));
    }
    children.push(ways_group(ui, data));
    children.push(approval_group(data));
    children.push(devices_group(ui, data));
    children.push(sessions_group(ui, data));
    column(18, children)
}

fn settings_row(item: Row) -> UiNode {
    let mut title = vec![bold(item.title, TextSize::Sm, UiTone::Default)];
    if let Some((label, tone)) = item.badge {
        title.push(badge(label, tone));
    }
    let mut lines = vec![row(8, title)];
    lines.extend(item.lines);
    let info = boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        lines,
    );
    let lead = boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(12),
            align: Some(Align::Center),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![icon_tile(item.icon, item.muted_icon), info],
    );
    let mut children = vec![lead];
    if !item.trailing.is_empty() {
        children.push(row(8, item.trailing));
    }
    boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        children,
    )
}

fn panel(children: Vec<UiNode>) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(14),
            padding_x: Some(16),
            padding_y: Some(16),
            bg: Some(SurfaceBg::Code),
            border: Some(BorderSide::Top),
            animation: Some(slide_up()),
            ..NodeStyle::default()
        },
        children,
    )
}

fn muted(value: impl Into<String>) -> UiNode {
    text(value, TextSize::Xs, UiTone::Muted)
}

fn mono(value: impl Into<String>, size: TextSize, tone: UiTone) -> UiNode {
    UiNode::RichText {
        value: value.into(),
        size,
        tone,
        bold: false,
        mono: true,
        color: None,
        size_px: None,
        weight: None,
    }
}

fn button(id: &str, label: &str, action: &str, variant: ButtonVariant, payload: Value) -> UiNode {
    Action::new(ID, id, SERVICE, action)
        .label(label)
        .variant(variant)
        .payload(payload)
        .build()
}

fn fact(label: &str, value: UiNode) -> UiNode {
    boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(12),
            align: Some(Align::Start),
            ..NodeStyle::default()
        },
        vec![
            boxed(
                NodeStyle {
                    width: Some(132),
                    ..NodeStyle::default()
                },
                vec![muted(label)],
            ),
            boxed(
                NodeStyle {
                    flex_grow: Some(1),
                    ..NodeStyle::default()
                },
                vec![value],
            ),
        ],
    )
}

fn host_of(address: &str) -> String {
    let Ok(url) = Url::parse(address) else {
        return address.to_owned();
    };
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        (None, _) => address.to_owned(),
    }
}

fn way_name(route: &ReportedEndpoint) -> (&'static str, &'static str) {
    let host = host_of(&route.http_base_url);
    let local = host.starts_with("localhost")
        || host.starts_with("127.")
        || host.starts_with("[::1]")
        || route.kind == "loopback";
    if local {
        ("Local address", "laptop")
    } else if host.contains(".ts.net") {
        ("Tailscale HTTPS", "globe")
    } else if route.kind == "tailnet" {
        ("Tailscale", "globe")
    } else if route.kind == "lan" {
        ("Local network", "laptop")
    } else {
        ("Your HTTPS address", "globe")
    }
}

fn way_row(route: &ReportedEndpoint) -> UiNode {
    let (name, icon) = way_name(route);
    settings_row(Row {
        icon,
        muted_icon: false,
        title: name.to_owned(),
        badge: None,
        lines: vec![mono(
            route.http_base_url.as_str(),
            TextSize::Xs,
            UiTone::Muted,
        )],
        trailing: Vec::new(),
    })
}

fn ways_group(ui: &UiState, data: &Data) -> UiNode {
    let mut rows: Vec<UiNode> = data
        .routes
        .iter()
        .filter(|route| route.kind != "relay")
        .map(way_row)
        .collect();
    rows.push(connect_block(ui, data));
    group(group_heading("WAYS IN"), rows)
}

fn connect_pill(status: &StatusRes) -> (String, UiTone) {
    let pill = match status.attempt_state {
        LinkAttemptState::Starting => ("Turning on…", UiTone::Muted),
        LinkAttemptState::Unlinking => ("Turning off…", UiTone::Muted),
        _ if status.linked && status.connector_missing => ("Connector stopped", UiTone::Warning),
        _ if status.linked => ("On", UiTone::Success),
        LinkAttemptState::Pending => ("Waiting for your approval", UiTone::Warning),
        _ => ("Off", UiTone::Muted),
    };
    (pill.0.to_owned(), pill.1)
}

fn connect_line(status: &StatusRes) -> String {
    match status.attempt_state {
        LinkAttemptState::Starting => "Asking Resident Labs for a link code…".to_owned(),
        LinkAttemptState::Unlinking => "Ending Connect sign-ins and closing the tunnel…".to_owned(),
        _ if status.linked => status
            .app
            .clone()
            .unwrap_or_else(|| "No address yet".to_owned()),
        LinkAttemptState::Pending => {
            "Approve the link on Resident Labs to finish turning it on.".to_owned()
        }
        LinkAttemptState::Failed => "The last try did not finish. Try again.".to_owned(),
        _ => "Opens Dyna from anywhere, signed in with your passkey, through a private tunnel."
            .to_owned(),
    }
}

fn status_error_row(message: &str) -> UiNode {
    settings_row(Row {
        icon: "shield-check",
        muted_icon: true,
        title: "Resident Labs Connect".to_owned(),
        badge: None,
        lines: vec![text(
            format!("Connect's status could not be read: {message}"),
            TextSize::Xs,
            UiTone::Danger,
        )],
        trailing: Vec::new(),
    })
}

fn connect_block(ui: &UiState, data: &Data) -> UiNode {
    let status = match &data.status {
        Ok(status) => status,
        Err(message) => return status_error_row(message),
    };
    let idle = !status.linked
        && matches!(
            status.attempt_state,
            LinkAttemptState::Idle | LinkAttemptState::Canceled | LinkAttemptState::Failed
        );
    let trailing = if idle {
        vec![button(
            "connect-start",
            "Turn on Connect",
            ACTION_START,
            ButtonVariant::Primary,
            json!({}),
        )]
    } else {
        Vec::new()
    };
    let line = if status.linked {
        mono(connect_line(status), TextSize::Xs, UiTone::Muted)
    } else {
        muted(connect_line(status))
    };
    let header = settings_row(Row {
        icon: "shield-check",
        muted_icon: !status.linked,
        title: "Resident Labs Connect".to_owned(),
        badge: Some(connect_pill(status)),
        lines: vec![line],
        trailing,
    });
    let mut blocks = vec![header];
    blocks.extend(connect_panel(ui, data, status));
    column(0, blocks)
}

fn connect_panel(ui: &UiState, data: &Data, status: &StatusRes) -> Option<UiNode> {
    if status.attempt_state == LinkAttemptState::Unlinking {
        return None;
    }
    if status.linked {
        return Some(linked_panel(ui, data, status));
    }
    (status.attempt_state == LinkAttemptState::Pending).then(|| pending_link_panel(status))
}

fn pending_link_panel(status: &StatusRes) -> UiNode {
    let mut children = vec![muted(
        "Open the approval page on any device signed in to Resident Labs. Check that it shows this code and key, then approve with your passkey.",
    )];
    if let Some(code) = &status.user_code {
        children.push(fact(
            "Code",
            mono(code.as_str(), TextSize::Base, UiTone::Default),
        ));
    }
    if let Some(fingerprint) = &status.fingerprint {
        children.push(fact(
            "Machine key",
            mono(fingerprint.as_str(), TextSize::Sm, UiTone::Default),
        ));
    }
    let mut actions = Vec::new();
    if let Some(url) = &status.url {
        children.push(fact(
            "Approval page",
            UiNode::SelectableText {
                id: "connect-approval-url".to_owned(),
                value: url.clone(),
                size: TextSize::Sm,
                tone: UiTone::Accent,
            },
        ));
        actions.push(
            Action::new(ID, "connect-copy-url", "client.clipboard", "copy")
                .icon("copy")
                .label("Copy approval link")
                .payload(json!({ "text": url }))
                .build(),
        );
    }
    actions.push(button(
        "connect-cancel",
        "Cancel",
        ACTION_CANCEL,
        ButtonVariant::Ghost,
        json!({}),
    ));
    children.push(row(8, actions));
    panel(children)
}

fn linked_panel(ui: &UiState, data: &Data, status: &StatusRes) -> UiNode {
    let mut children = Vec::new();
    if status.connector_missing {
        children.push(text(
            "The tunnel connector (cloudflared) is not running, so the Connect address does not answer. Install cloudflared or start it, and Connect picks it up.",
            TextSize::Xs,
            UiTone::Warning,
        ));
    }
    let facts = [
        ("Machine", status.name.clone(), false),
        ("Owner", data.owner.clone(), false),
        ("Address", status.app.clone(), true),
        ("Sign-in service", status.relay.clone(), true),
        ("Machine key", status.fingerprint.clone(), true),
    ];
    for (label, value, code) in facts {
        if let Some(value) = value {
            let node = if code {
                mono(value, TextSize::Sm, UiTone::Default)
            } else {
                text(value, TextSize::Sm, UiTone::Default)
            };
            children.push(fact(label, node));
        }
    }
    children.push(UiNode::Divider);
    children.push(unlink_row(ui));
    panel(children)
}

fn unlink_row(ui: &UiState) -> UiNode {
    if ui.confirm == Some(Confirm::Unlink) {
        return justify_row(
            12,
            Justify::Between,
            vec![
                bold(
                    "Turn off Connect? Every Connect sign-in ends now.",
                    TextSize::Xs,
                    UiTone::Danger,
                ),
                row(
                    8,
                    vec![
                        button(
                            "connect-keep",
                            "Keep on",
                            ACTION_KEEP,
                            ButtonVariant::Ghost,
                            json!({}),
                        ),
                        button(
                            "connect-unlink",
                            "Turn off",
                            ACTION_UNLINK,
                            ButtonVariant::Danger,
                            json!({}),
                        ),
                    ],
                ),
            ],
        );
    }
    justify_row(
        12,
        Justify::Between,
        vec![
            muted("Connect sign-ins end. Trusted devices stay trusted."),
            button(
                "connect-unlink-ask",
                "Turn off Connect…",
                ACTION_UNLINK_ASK,
                ButtonVariant::Secondary,
                json!({}),
            ),
        ],
    )
}

fn approval_group(data: &Data) -> UiNode {
    let required = data
        .status
        .as_ref()
        .is_ok_and(|status| status.settings.require_device_approval);
    let toggle = UiNode::ToggleSwitch {
        id: "connect-require-approval".to_owned(),
        label: None,
        checked: required,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_REQUIRE_APPROVAL.to_owned(),
        payload: json!({ "checked": !required }),
    };
    let mut rows = vec![settings_row(Row {
        icon: "user",
        muted_icon: !required,
        title: "Require approval for new devices".to_owned(),
        badge: None,
        lines: vec![muted(
            "A browser that signs in through Connect for the first time waits until you approve it here.",
        )],
        trailing: vec![toggle],
    })];
    rows.extend(
        data.devices
            .pending
            .iter()
            .map(|pending| pending_row(pending, data.now)),
    );
    let heading = match data.devices.pending.len() {
        0 => "DEVICE APPROVAL".to_owned(),
        n => format!("DEVICE APPROVAL · {n} WAITING"),
    };
    group(group_heading(&heading), rows)
}

fn pending_row(pending: &PendingApproval, now: i64) -> UiNode {
    let payload = json!({ "jkt": &pending.jkt });
    settings_row(Row {
        icon: "laptop",
        muted_icon: false,
        title: pending.verification_code.clone(),
        badge: Some(("Waiting".to_owned(), UiTone::Warning)),
        lines: vec![muted(format!(
            "{} · asks for {} more",
            host_of(&pending.origin),
            left(now, pending.expires_at)
        ))],
        trailing: vec![
            button(
                &format!("connect-deny-{}", pending.verification_code),
                "Deny",
                ACTION_DENY,
                ButtonVariant::Ghost,
                payload.clone(),
            ),
            button(
                &format!("connect-approve-{}", pending.verification_code),
                "Approve",
                ACTION_APPROVE,
                ButtonVariant::Primary,
                payload,
            ),
        ],
    })
}

fn revoke_controls(ask: bool, kind: &str, key: &str, payload: Value) -> Vec<UiNode> {
    let (ask_action, do_action) = if kind == "device" {
        (ACTION_REVOKE_DEVICE_ASK, ACTION_REVOKE_DEVICE)
    } else {
        (ACTION_REVOKE_SESSION_ASK, ACTION_REVOKE_SESSION)
    };
    if !ask {
        return vec![button(
            &format!("connect-revoke-{kind}-ask-{key}"),
            "Revoke",
            ask_action,
            ButtonVariant::Ghost,
            payload,
        )];
    }
    vec![
        button(
            &format!("connect-keep-{kind}-{key}"),
            "Keep",
            ACTION_KEEP,
            ButtonVariant::Ghost,
            json!({}),
        ),
        button(
            &format!("connect-revoke-{kind}-{key}"),
            "Revoke",
            do_action,
            ButtonVariant::Danger,
            payload,
        ),
    ]
}

fn device_name(label: &str) -> String {
    if label.trim().is_empty() {
        "Browser".to_owned()
    } else {
        label.to_owned()
    }
}

fn device_row(ui: &UiState, device: &TrustedDevice, now: i64) -> UiNode {
    let asking = ui.confirm == Some(Confirm::Device(device.jkt.clone()));
    let mut lines = vec![muted(format!(
        "{} · trusted {} · last seen {}",
        device.verification_code,
        ago(now, device.trusted_at),
        ago(now, device.last_seen)
    ))];
    if asking {
        lines.push(text(
            "Revoke? Its sign-ins end, and it must be approved again.",
            TextSize::Xs,
            UiTone::Danger,
        ));
    }
    settings_row(Row {
        icon: "laptop",
        muted_icon: false,
        title: device_name(&device.label),
        badge: None,
        lines,
        trailing: revoke_controls(
            asking,
            "device",
            &device.verification_code,
            json!({ "jkt": &device.jkt }),
        ),
    })
}

fn empty_row(icon: &'static str, title: &str, line: &str) -> UiNode {
    settings_row(Row {
        icon,
        muted_icon: true,
        title: title.to_owned(),
        badge: None,
        lines: vec![muted(line)],
        trailing: Vec::new(),
    })
}

fn devices_group(ui: &UiState, data: &Data) -> UiNode {
    let trusted = &data.devices.trusted;
    let rows = if trusted.is_empty() {
        vec![empty_row(
            "laptop",
            "No trusted devices yet",
            "A browser becomes trusted the first time it signs in through Connect, or when you approve it.",
        )]
    } else {
        trusted
            .iter()
            .map(|device| device_row(ui, device, data.now))
            .collect()
    };
    group(
        group_heading(&format!("TRUSTED DEVICES · {}", trusted.len())),
        rows,
    )
}

fn session_row(ui: &UiState, data: &Data, session: &SessionSummary) -> UiNode {
    let asking = !session.revoked && ui.confirm == Some(Confirm::Session(session.id.clone()));
    let device = data
        .devices
        .trusted
        .iter()
        .find(|device| device.jkt == session.jkt);
    let code = device.map_or_else(
        || device_verification_code(&session.jkt),
        |device| device.verification_code.clone(),
    );
    let name = device.map_or_else(|| "Browser".to_owned(), |d| device_name(&d.label));
    let ending = session.end.saturating_sub(data.now) <= WARN_BEFORE_END;
    let mut lines = vec![muted(format!(
        "{code} · {} · signed in {}",
        host_of(&session.origin),
        ago(data.now, session.created)
    ))];
    if asking {
        lines.push(text(
            "Revoke? This browser is signed out here.",
            TextSize::Xs,
            UiTone::Danger,
        ));
    }
    settings_row(Row {
        icon: "key-round",
        muted_icon: session.revoked,
        title: name,
        badge: if session.revoked {
            Some(("Revoked".to_owned(), UiTone::Danger))
        } else {
            ending.then(|| {
                (
                    format!("Ends in {}", left(data.now, session.end)),
                    UiTone::Warning,
                )
            })
        },
        lines,
        trailing: if session.revoked {
            Vec::new()
        } else {
            revoke_controls(
                asking,
                "session",
                &session.id,
                json!({ "session_id": &session.id }),
            )
        },
    })
}

fn sessions_group(ui: &UiState, data: &Data) -> UiNode {
    let rows = if data.sessions.is_empty() {
        vec![empty_row(
            "key-round",
            "Nobody is signed in through Connect",
            "Each browser signed in through Connect shows here until its sign-in ends or you revoke it.",
        )]
    } else {
        data.sessions
            .iter()
            .map(|session| session_row(ui, data, session))
            .collect()
    };
    let active = data
        .sessions
        .iter()
        .filter(|session| !session.revoked)
        .count();
    group(group_heading(&format!("SIGNED IN · {active}")), rows)
}
