use dyna_room::api::SessionRecord;
use nacho_contracts::runtime::{ListRuntimesRes, RuntimeReadiness};
use nacho_contracts::ui::{
    AnimationEasing, AnimationKind, AnimationSpec, ButtonVariant, DropdownItem, DropdownSearch,
    DropdownTriggerStyle, MenuDivider, MenuPlacement, SuggestGroup, UiNode, UiTone,
};
use serde::Deserialize;
use serde_json::json;

use super::nodes::Action;
use crate::manifest::{ID, SERVICE};
use crate::ui::UI_SERVICE;

pub(crate) struct ComposerData {
    pub(crate) field_id: String,
    pub(crate) name: String,
    pub(crate) action_id: &'static str,
    pub(crate) running: bool,
    pub(crate) attachment_scope: Option<String>,
    pub(crate) bottom_left: Vec<UiNode>,
    pub(crate) suggest: Vec<SuggestGroup>,
}

#[derive(Deserialize)]
pub(super) struct ProfileOption {
    pub(super) name: String,
    #[serde(default)]
    pub(super) model: String,
}

pub(super) fn composer_surface(data: ComposerData) -> UiNode {
    let placeholder = if data.running {
        "Send a follow-up to steer the current turn...".to_owned()
    } else {
        format!("Message {}", data.name)
    };
    let bottom_right = composer_right(&data.field_id, data.action_id, data.running);
    UiNode::Composer {
        field_id: data.field_id,
        placeholder,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: data.action_id.to_owned(),
        supports_attachments: data.attachment_scope.is_some(),
        attachment_hint: None,
        attachment_scope: data.attachment_scope,
        bottom_left: data.bottom_left,
        bottom_right,
        suggest: data.suggest,
    }
}

pub(super) fn profile_picker(session: &SessionRecord, profiles: &[ProfileOption]) -> UiNode {
    let label = if session.profile.is_empty() {
        "Choose a profile".to_owned()
    } else {
        session.profile.clone()
    };
    let mut items: Vec<DropdownItem> = profiles
        .iter()
        .map(|profile| profile_item(session, profile))
        .collect();
    items.push(configure_profiles_item(&session.id, !profiles.is_empty()));
    UiNode::Dropdown {
        id: format!("dyna.rooms.session-profile.{}", session.id),
        label,
        subtitle: None,
        icon: Some("sparkles".to_owned()),
        avatar: None,
        status_tone: None,
        variant: ButtonVariant::Ghost,
        trigger_style: DropdownTriggerStyle::Default,
        placement: MenuPlacement::Top,
        menu_animation: Some(AnimationSpec {
            kind: AnimationKind::SlideDown,
            duration_ms: 130,
            easing: AnimationEasing::EaseOut,
            repeat: false,
            live: false,
        }),
        search: DropdownSearch::Auto,
        custom_action: None,
        items,
        side_panel: None,
    }
}

fn profile_item(session: &SessionRecord, profile: &ProfileOption) -> DropdownItem {
    DropdownItem {
        id: format!("dyna.rooms.session-profile.{}.{}", session.id, profile.name),
        label: profile.name.clone(),
        value: None,
        subtitle: (!profile.model.is_empty()).then(|| profile.model.clone()),
        icon: None,
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::None,
        active: profile.name == session.profile,
        disabled: false,
        tone: UiTone::Default,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "rooms.set_profile".to_owned(),
        payload: json!({
            "room_id": session.room_id,
            "session_id": session.id,
            "profile": profile.name,
        }),
        pin: None,
    }
}

fn configure_profiles_item(session_id: &str, divider: bool) -> DropdownItem {
    DropdownItem {
        id: format!("dyna.rooms.session-profile.{session_id}.configure"),
        label: "Configure profiles...".to_owned(),
        value: None,
        subtitle: None,
        icon: Some("sliders-horizontal".to_owned()),
        badge: None,
        group: None,
        group_icon: None,
        divider: if divider {
            MenuDivider::Before
        } else {
            MenuDivider::None
        },
        active: false,
        disabled: false,
        tone: UiTone::Default,
        service: UI_SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "ui.set_settings_tab".to_owned(),
        payload: json!({ "tab": "profiles" }),
        pin: None,
    }
}

pub(super) fn runtime_picker(
    session: &SessionRecord,
    room_runtime: Option<&str>,
    runtimes: &ListRuntimesRes,
    active_runtime: Option<&str>,
) -> UiNode {
    let fallback_id = room_runtime
        .map(str::trim)
        .filter(|rt| !rt.is_empty())
        .unwrap_or(runtimes.default_runtime_id.as_str());
    let default_name = runtime_label(runtimes, fallback_id);
    let default_label = format!("Default ({default_name})");
    let effective = active_runtime.map(str::trim).filter(|rt| !rt.is_empty());
    let active_target =
        effective.and_then(|id| runtimes.runtimes.iter().find(|rt| rt.id == id));
    let label = match (effective, active_target) {
        (_, Some(target)) => target.label.clone(),
        (Some(id), None) => format!("{id} (unavailable)"),
        (None, None) => "Runtime unavailable".to_owned(),
    };
    let mut items = vec![runtime_item(session, "default", default_label, None, false)];
    for target in runtimes
        .runtimes
        .iter()
        .filter(|rt| rt.readiness == RuntimeReadiness::Ready)
    {
        let active = active_target.is_some_and(|cur| cur.id == target.id);
        items.push(runtime_item(
            session,
            &target.id,
            target.label.clone(),
            Some(&target.id),
            active,
        ));
    }
    items.push(configure_runtimes_item(&session.id));
    UiNode::Dropdown {
        id: format!("dyna.rooms.session-runtime.{}", session.id),
        label,
        subtitle: None,
        icon: Some("server".to_owned()),
        avatar: None,
        status_tone: None,
        variant: ButtonVariant::Ghost,
        trigger_style: DropdownTriggerStyle::Default,
        placement: MenuPlacement::Top,
        menu_animation: Some(AnimationSpec {
            kind: AnimationKind::SlideDown,
            duration_ms: 130,
            easing: AnimationEasing::EaseOut,
            repeat: false,
            live: false,
        }),
        search: DropdownSearch::Auto,
        custom_action: None,
        items,
        side_panel: None,
    }
}

fn runtime_label<'a>(runtimes: &'a ListRuntimesRes, id: &'a str) -> &'a str {
    runtimes
        .runtimes
        .iter()
        .find(|rt| rt.id == id)
        .map_or(if id.is_empty() { "This machine" } else { id }, |rt| {
            rt.label.as_str()
        })
}

fn runtime_item(
    session: &SessionRecord,
    key: &str,
    label: String,
    runtime: Option<&str>,
    active: bool,
) -> DropdownItem {
    DropdownItem {
        id: format!("dyna.rooms.session-runtime.{}.{key}", session.id),
        label,
        value: None,
        subtitle: None,
        icon: None,
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::None,
        active,
        disabled: false,
        tone: UiTone::Default,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "rooms.set_runtime".to_owned(),
        payload: json!({
            "room_id": session.room_id,
            "session_id": session.id,
            "runtime": runtime,
        }),
        pin: None,
    }
}

fn configure_runtimes_item(session_id: &str) -> DropdownItem {
    DropdownItem {
        id: format!("dyna.rooms.session-runtime.{session_id}.configure"),
        label: "Configure runtimes...".to_owned(),
        value: None,
        subtitle: None,
        icon: Some("sliders-horizontal".to_owned()),
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::Before,
        active: false,
        disabled: false,
        tone: UiTone::Default,
        service: UI_SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "ui.set_settings_tab".to_owned(),
        payload: json!({ "tab": "runtimes" }),
        pin: None,
    }
}

fn composer_right(field_id: &str, action_id: &str, running: bool) -> Vec<UiNode> {
    let send = Action::new(&format!("conv-send-{field_id}"), SERVICE, action_id)
        .icon("arrow-up")
        .tooltip(if running {
            "Queue follow-up (Enter)"
        } else {
            "Send message (Enter)"
        })
        .variant(ButtonVariant::CircleSend)
        .fields(&[field_id])
        .build();
    if !running {
        return vec![send];
    }
    let stop = Action::new(&format!("conv-stop-{field_id}"), SERVICE, "rooms.stop_turn")
        .icon("square")
        .tooltip("Stop generating")
        .variant(ButtonVariant::CircleStop)
        .build();
    vec![stop, send]
}
