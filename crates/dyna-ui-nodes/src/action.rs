use nacho_contracts::ui::{ButtonVariant, UiNode};
use serde_json::Value;

pub struct Action {
    id: String,
    plugin_id: String,
    service: String,
    action_id: String,
    variant: ButtonVariant,
    icon: Option<String>,
    label: Option<String>,
    tooltip: Option<String>,
    payload: Value,
    field_ids: Vec<String>,
    disabled: bool,
}

impl Action {
    pub fn new(plugin_id: &str, id: &str, service: &str, action_id: &str) -> Self {
        Self {
            id: id.to_owned(),
            plugin_id: plugin_id.to_owned(),
            service: service.to_owned(),
            action_id: action_id.to_owned(),
            variant: ButtonVariant::Secondary,
            icon: None,
            label: None,
            tooltip: None,
            payload: Value::Null,
            field_ids: Vec::new(),
            disabled: false,
        }
    }

    #[must_use]
    pub fn icon(mut self, name: &str) -> Self {
        self.icon = Some(name.to_owned());
        self
    }

    #[must_use]
    pub fn label(mut self, text: &str) -> Self {
        self.label = Some(text.to_owned());
        self
    }

    #[must_use]
    pub fn tooltip(mut self, text: &str) -> Self {
        self.tooltip = Some(text.to_owned());
        self
    }

    #[must_use]
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    #[must_use]
    pub fn payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }

    #[must_use]
    pub fn fields<S: AsRef<str>>(mut self, ids: impl IntoIterator<Item = S>) -> Self {
        self.field_ids = ids.into_iter().map(|id| id.as_ref().to_owned()).collect();
        self
    }

    #[must_use]
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn build(self) -> UiNode {
        UiNode::ActionButton {
            id: self.id,
            label: self.label,
            icon: self.icon,
            tooltip: self.tooltip,
            variant: self.variant,
            service: self.service,
            plugin_id: self.plugin_id,
            action_id: self.action_id,
            payload: self.payload,
            field_ids: self.field_ids,
            disabled: self.disabled,
        }
    }
}
