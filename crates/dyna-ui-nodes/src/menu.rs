use nacho_contracts::ui::{
    ButtonVariant, DropdownItem, DropdownTriggerStyle, MenuDivider, MenuPlacement, UiNode, UiTone,
};
use serde_json::Value;

use crate::menu_slide_down;

pub struct Dropdown {
    id: String,
    label: String,
    variant: ButtonVariant,
    items: Vec<DropdownItem>,
}

impl Dropdown {
    pub fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            variant: ButtonVariant::Ghost,
            items: Vec::new(),
        }
    }

    #[must_use]
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    #[must_use]
    pub fn items(mut self, items: Vec<DropdownItem>) -> Self {
        self.items = items;
        self
    }

    pub fn build(self) -> UiNode {
        UiNode::Dropdown {
            id: self.id,
            label: self.label,
            subtitle: None,
            icon: None,
            avatar: None,
            status_tone: None,
            variant: self.variant,
            trigger_style: DropdownTriggerStyle::Default,
            placement: MenuPlacement::Bottom,
            menu_animation: Some(menu_slide_down()),
            items: self.items,
            side_panel: None,
        }
    }
}

pub struct MenuItem {
    id: String,
    label: String,
    plugin_id: String,
    service: String,
    action_id: String,
    payload: Value,
}

impl MenuItem {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            plugin_id: String::new(),
            service: String::new(),
            action_id: String::new(),
            payload: Value::Null,
        }
    }

    #[must_use]
    pub fn target(mut self, plugin_id: &str, service: &str, action_id: &str) -> Self {
        self.plugin_id = plugin_id.to_owned();
        self.service = service.to_owned();
        self.action_id = action_id.to_owned();
        self
    }

    #[must_use]
    pub fn payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }

    pub fn build(self) -> DropdownItem {
        DropdownItem {
            id: self.id,
            label: self.label,
            subtitle: None,
            icon: None,
            badge: None,
            group: None,
            group_icon: None,
            divider: MenuDivider::None,
            active: false,
            disabled: false,
            tone: UiTone::Default,
            service: self.service,
            plugin_id: self.plugin_id,
            action_id: self.action_id,
            payload: self.payload,
            pin: None,
        }
    }
}
