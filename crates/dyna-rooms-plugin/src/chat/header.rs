fn clean_title(raw: &str, max_chars: usize) -> String {
    let single: String = raw.split_whitespace().collect::<Vec<&str>>().join(" ");
    if single.chars().count() <= max_chars {
        return single;
    }
    let prefix: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

struct HeaderData<'a> {
    title: &'a str,
    parent: Option<&'a (String, String)>,
    active: &'a RuntimeTarget,
    project: Option<&'a ProjectInfo>,
    git: &'a GitStatusRes,
    studio: &'a StudioState,
    has_messages: bool,
    header_extra: Vec<UiNode>,
}

fn header(data: HeaderData<'_>) -> UiNode {
    let project_name = data
        .project
        .map_or("Workspace", |project| project.name.as_str());
    let mut left = Vec::new();
    if !data.studio.sidebar_open {
        left.push(UiNode::WindowControls);
    }
    if let Some((parent_id, parent_title)) = data.parent {
        let back = Action::new("conv-back-parent", "service.ui.shell", "select_session")
            .icon("arrow-left")
            .label(parent_title)
            .tooltip("Back to parent thread")
            .variant(ButtonVariant::Ghost)
            .payload(json!({ "session_id": parent_id }))
            .build();
        left.push(nodes::row(
            6,
            vec![
                back,
                nodes::text("/", TextSize::Sm, UiTone::Muted),
                nodes::badge("Subagent", UiTone::Accent),
                nodes::bold(data.title, TextSize::Sm, UiTone::Default),
            ],
        ));
    } else {
        left.push(nodes::row(
            6,
            vec![
                nodes::icon("folder", 13, UiTone::Muted),
                nodes::text(project_name, TextSize::Sm, UiTone::Muted),
                nodes::text("/", TextSize::Sm, UiTone::Muted),
                nodes::bold(data.title, TextSize::Sm, UiTone::Default),
            ],
        ));
    }
    if data.has_messages {
        left.push(nodes::badge(data.active.label.as_str(), UiTone::Muted));
    }
    let mut right = data.header_extra;
    if data.has_messages {
        let drawer_open = is_drawer_open(&data.studio.drawer);
        right.push(right_actions(data.git, drawer_open));
    }
    let bar_children = vec![nodes::row(10, left), nodes::row(8, right)];
    nodes::boxed(header_style(), bar_children)
}

fn header_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        height: Some(46),
        padding_x: Some(18),
        border: Some(BorderSide::Bottom),
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        window_region: WindowRegion::Drag,
        ..NodeStyle::default()
    }
}
