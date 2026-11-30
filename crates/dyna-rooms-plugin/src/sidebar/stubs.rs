pub(crate) struct StudioState {
    pub search_query: String,
    pub active_view: String,
    pub selected_session_id: Option<String>,
}

pub(crate) struct RuntimeTarget {
    pub label: String,
}

pub(crate) struct RuntimeView;

impl RuntimeView {
    pub(crate) fn target_for(&self, _session_id: &str) -> RuntimeTarget {
        RuntimeTarget {
            label: String::new(),
        }
    }
}

pub(crate) mod runtime {
    use super::RuntimeTarget;

    pub(crate) fn icon(_target: &RuntimeTarget) -> &str {
        "message-square"
    }
}

pub(crate) struct ProjectEntry {
    pub name: String,
    pub git_branch: Option<String>,
}

pub(crate) struct ProjectView {
    pub active: Option<ProjectEntry>,
}
