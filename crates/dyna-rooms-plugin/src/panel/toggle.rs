fn is_drawer_open(drawer: &str) -> bool {
    !drawer.is_empty() && drawer != "closed"
}

fn stage_body(main: Vec<UiNode>, drawer_nodes: Vec<UiNode>) -> UiNode {
    let mut cols = vec![nodes::stage(main)];
    cols.extend(drawer_nodes);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            full_height: true,
            ..NodeStyle::default()
        },
        cols,
    )
}

fn right_actions(git: &GitStatusRes, drawer_open: bool) -> UiNode {
    let dirty = git.total_additions + git.total_deletions > 0;
    let mut toggle = Action::new("conv-drawer-changes", "service.ui.shell", "toggle_panel")
        .icon(if dirty { "file-diff" } else { "file-code" })
        .tooltip(if drawer_open {
            "Hide workbench"
        } else {
            "Show workbench"
        })
        .variant(if dirty || drawer_open {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Icon
        });
    if dirty {
        toggle = toggle.label(&format!("+{} -{}", git.total_additions, git.total_deletions));
    }
    toggle.build()
}
