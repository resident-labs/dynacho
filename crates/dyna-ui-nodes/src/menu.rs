use nacho_contracts::ui::{
    ButtonVariant, DropdownItem, DropdownSearch, DropdownTriggerStyle, MenuDivider, MenuPlacement,
    UiActionTarget, UiNode, UiTone,
};
use serde_json::Value;

use crate::menu_slide_down;

pub struct Dropdown {
    id: String,
    label: String,
    search: DropdownSearch,
    custom_action: Option<UiActionTarget>,
    items: Vec<DropdownItem>,
}

impl Dropdown {
    pub fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            search: DropdownSearch::Auto,
            custom_action: None,
            items: Vec::new(),
        }
    }

    #[must_use]
    pub fn search(mut self, search: DropdownSearch) -> Self {
        self.search = search;
        self
    }

    #[must_use]
    pub fn custom_action(mut self, action: Option<UiActionTarget>) -> Self {
        self.custom_action = action;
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
            variant: ButtonVariant::Secondary,
            trigger_style: DropdownTriggerStyle::Default,
            placement: MenuPlacement::Bottom,
            menu_animation: Some(menu_slide_down()),
            search: self.search,
            custom_action: self.custom_action,
            items: self.items,
            side_panel: None,
        }
    }
}

pub struct MenuItem {
    id: String,
    label: String,
    subtitle: Option<String>,
    value: Option<String>,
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
            subtitle: None,
            value: None,
            plugin_id: plugin_id.to_owned(),
            service: service.to_owned(),
            action_id: action_id.to_owned(),
            payload: Value::Null,
        }
    }

    #[must_use]
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    #[must_use]
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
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
            value: self.value,
            subtitle: self.subtitle,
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
