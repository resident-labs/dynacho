pub(crate) async fn load_status<H: Host>(host: &H, session_id: Option<&str>) -> ComputeStatus {
    let Some(session_id) = session_id else {
        return ComputeStatus::default();
    };
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    call_json::<_, _, ComputeStatus>(host, services::RUNTIMES, "compute_status", &req)
        .await
        .unwrap_or_default()
}

pub(crate) fn is_visible(status: &ComputeStatus) -> bool {
    status.state != ComputeState::None
}

pub(crate) fn section(status: &ComputeStatus, remote_dirty: usize) -> UiNode {
    let (label, tone, icon) = state_meta(status);
    let mut left_items = vec![
        nodes::icon(icon, 13, tone),
        nodes::text(label, TextSize::Xs, tone),
    ];
    if let Some(size) = &status.instance_size {
        left_items.push(nodes::mono(size, TextSize::Xs, UiTone::Muted));
    }
    let mut actions = Vec::new();
    if status.can_pull_changes && remote_dirty > 0 {
        actions.push(
            Action::new("compute-pull-changes", SERVICE, "pull_changes")
                .icon("download")
                .label("Pull")
                .tooltip("Pull remote changes to local workspace")
                .variant(ButtonVariant::Ghost)
                .payload(json!({ "session_id": &status.session_id }))
                .build(),
        );
    }
    if status.can_sleep {
        actions.push(
            Action::new("compute-sleep", SERVICE, "sleep_compute")
                .icon("moon")
                .label("Sleep")
                .tooltip("Sleep remote build container")
                .variant(ButtonVariant::Ghost)
                .payload(json!({ "session_id": &status.session_id }))
                .build(),
        );
    }
    let mut row_items = vec![nodes::row(6, left_items)];
    if !actions.is_empty() {
        row_items.push(nodes::row(4, actions));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            padding_x: Some(8),
            padding_y: Some(4),
            gap: Some(6),
            ..NodeStyle::default()
        },
        row_items,
    )
}

fn state_meta(status: &ComputeStatus) -> (&'static str, UiTone, &'static str) {
    match status.state {
        ComputeState::Awake => ("Container · Awake", UiTone::Success, "cpu"),
        ComputeState::Waking => ("Container · Waking", UiTone::Accent, "cpu"),
        ComputeState::Sleeping => ("Container · Sleeping", UiTone::Muted, "cpu"),
        ComputeState::IsolateOnly => ("Isolate", UiTone::Muted, "zap"),
        ComputeState::None => ("Local", UiTone::Muted, "laptop"),
    }
}
