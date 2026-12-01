fn is_drawer_open(drawer: &str) -> bool {
    !drawer.is_empty() && drawer != "closed"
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
