use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::ui::UiNode;

use crate::host::Host;

#[derive(Debug, Clone, Default)]
pub(crate) struct StudioState {
    pub selected_provider_id: String,
    pub sidebar_open: bool,
    pub status_banner: Option<String>,
    pub settings_tab: String,
    pub theme_mode: String,
    pub use_system_titlebar: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ProviderState {
    pub ready: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ProvidersView {
    pub state: ProviderState,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ProjectsView {
    pub projects: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PermissionsView;

pub(crate) async fn load_permissions<H: Host>(_host: &H) -> Option<PermissionsView> {
    None
}

pub(crate) fn permissions_section(_perms: Option<&PermissionsView>) -> UiNode {
    UiNode::Spacer
}

pub(crate) fn projects_section(_projects: &ProjectsView) -> UiNode {
    UiNode::Spacer
}

pub(crate) fn providers_section(_providers: &ProvidersView) -> UiNode {
    UiNode::Spacer
}

pub(crate) fn runtimes_section(_runtimes: &ListRuntimesRes) -> UiNode {
    UiNode::Spacer
}

pub(crate) mod chat {
    use nacho_contracts::ui::UiNode;

    use crate::host::Host;

    pub(crate) fn banner(_message: &str) -> UiNode {
        UiNode::Spacer
    }

    pub(crate) async fn shell_slot<H: Host>(_host: &H, _slot: &str) -> Vec<UiNode> {
        Vec::new()
    }
}

pub(crate) mod providers {
    use super::ProvidersView;
    use crate::host::Host;

    pub(crate) async fn load<H: Host>(_host: &H, _selected: &str) -> ProvidersView {
        ProvidersView::default()
    }
}

pub(crate) mod projects {
    use super::ProjectsView;
    use crate::host::Host;

    pub(crate) async fn load<H: Host>(_host: &H) -> ProjectsView {
        ProjectsView::default()
    }
}

pub(crate) mod runtime {
    use nacho_contracts::runtime::ListRuntimesRes;

    use crate::host::Host;

    pub(crate) async fn list<H: Host>(_host: &H) -> ListRuntimesRes {
        ListRuntimesRes::default()
    }
}
