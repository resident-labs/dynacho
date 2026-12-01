use nacho_contracts::ui::{
    ButtonVariant, DropdownItem, DropdownSearch, DropdownTriggerStyle, MenuDivider, MenuPlacement,
    UiNode, UiTone,
};
use serde_json::Value;

use crate::menu_slide_down;

pub struct Dropdown {
    id: String,
    label: String,
    items: Vec<DropdownItem>,
}

impl Dropdown {
    pub fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            items: Vec::new(),
        }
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
            variant: ButtonVariant::Secondary,
            trigger_style: DropdownTriggerStyle::Default,
            placement: MenuPlacement::Bottom,
            menu_animation: Some(menu_slide_down()),
            search: DropdownSearch::Auto,
            custom_action: None,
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
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        plugin_id: &str,
        service: &str,
        action_id: &str,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            plugin_id: plugin_id.to_owned(),
            service: service.to_owned(),
            action_id: action_id.to_owned(),
            payload: Value::Null,
        }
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
            value: None,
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
