pub(crate) async fn render<H: Host>(host: &H) -> Result<Value, HostError> {
    let mut studio = state::load(host).await?;
    studio.changes_expanded = state::load_changes_expanded(host).await;
    let ctx = load_drawer_context(host, &studio).await;
    let extra_tabs = load_extra_tabs(host).await;
    let dirty = ctx.status.as_ref().map_or(0, |git| git.files.len());
    let body = body(host, &studio, &ctx, &extra_tabs).await;
    let frame_children = vec![
        header(&studio, dirty, ctx.agents_view.active_count, &extra_tabs),
        body,
    ];
    encode(&UiSurface {
        id: SURFACE_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: PRIORITY,
        root: nodes::frame(frame_children),
    })
}

fn header(
    studio: &StudioState,
    dirty: usize,
    active_agents: usize,
    extra_tabs: &[DrawerTabExt],
) -> UiNode {
    let changes_label = if dirty > 0 {
        format!("Changes {dirty}")
    } else {
        "Changes".to_owned()
    };
    let agents_label = if active_agents > 0 {
        format!("Agents {active_agents}")
    } else {
        "Agents".to_owned()
    };
    let mut buttons = vec![
        tab(studio, "changes", "git-branch", changes_label.as_str()),
        tab(studio, "files", "file-code", "Files"),
        tab(studio, "agents", "bot", agents_label.as_str()),
    ];
    for extra in extra_tabs {
        buttons.push(tab(studio, &extra.id, &extra.icon, &extra.label));
    }
    let tabs = nodes::row(4, buttons);
    nodes::boxed(nodes::header_style(), vec![tabs])
}

fn tab(studio: &StudioState, name: &str, icon: &str, label: &str) -> UiNode {
    let active = studio.drawer_is(name);
    Action::new(&format!("drawer-tab-{name}"), SERVICE, "set_drawer")
        .icon(icon)
        .label(label)
        .variant(if active {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Ghost
        })
        .payload(json!({ "drawer": name }))
        .build()
}

async fn body<H: Host>(
    host: &H,
    studio: &StudioState,
    ctx: &DrawerContext,
    extra_tabs: &[DrawerTabExt],
) -> UiNode {
    let custom_tab = extra_tabs.iter().find(|t| studio.drawer_is(&t.id));
    let mut children = if let Some(extra) = custom_tab {
        call_json::<_, _, RenderSlotRes>(
            host,
            "service.ui.shell",
            "render_slot",
            &json!({ "slot": extra.slot }),
        )
        .await
        .map_or_else(|_| Vec::new(), |res| res.nodes)
    } else if studio.drawer_is("files") {
        files_panel(host, studio, &ctx.view).await
    } else if studio.drawer_is("agents") {
        agents::panel(&ctx.agents_view, studio)
    } else {
        changes_panel(host, studio, ctx).await
    };
    if custom_tab.is_none() && compute::is_visible(&ctx.compute) && !studio.drawer_is("agents") {
        children.push(UiNode::Divider);
        children.push(compute::section(&ctx.compute, ctx.remote_dirty));
    }
    if custom_tab.is_none() && !studio.drawer_is("agents") {
        let lineage_view = lineage::load(host, studio).await;
        if lineage_view.has_any() {
            let prev_open = state::load_prev_agents_expanded(host).await;
            let show_all = state::load_prev_agents_all(host).await;
            children.push(UiNode::Divider);
            children.push(lineage::section(&lineage_view, prev_open, show_all));
        }
    }
    UiNode::Scroll {
        id: "drawer-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(12),
            padding_y: Some(10),
            gap: Some(6),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children,
    }
}
