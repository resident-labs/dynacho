use nacho_contracts::providers::ProviderPreset;
use nacho_contracts::ui::{ButtonVariant, Justify, TextSize, UiNode, UiTone};
use serde_json::json;

use super::editor::{choice_label, editor_panel};
use super::nodes::{self, Action, Dropdown, MenuItem, Row};
use super::{
    ACTION_CLOSE, ACTION_HOST_DEFAULT, ACTION_NEW, ACTION_OPEN, ACTION_ROOM_DEFAULT, ACTION_SEARCH,
    Data, RoomRow, UiState,
};
use crate::manifest::{ID, SERVICE};
use crate::models::{Profile, Route};

const SHOWN: usize = 100;

pub(crate) fn section(ui: &UiState, data: &Data) -> UiNode {
    let mut children = vec![nodes::section_title(
        "Profiles",
        "Each profile names a model and where it runs. Agents choose one by its ratings and description.",
    )];
    let profiles = match &data.profiles {
        Ok(profiles) => profiles,
        Err(message) => {
            children.push(nodes::text(
                format!("Profiles couldn't be read: {message}"),
                TextSize::Xs,
                UiTone::Danger,
            ));
            return nodes::column(18, children);
        }
    };
    if let Some(notice) = &ui.notice {
        children.push(nodes::text(notice.as_str(), TextSize::Xs, UiTone::Success));
    }
    let creating = ui.editor.as_ref().is_some_and(|e| e.existing.is_none());
    if profiles.is_empty() && !creating {
        children.push(empty_state());
        return nodes::column(18, children);
    }
    if !profiles.is_empty() {
        children.push(toolbar(ui));
    }
    if creating {
        children.push(new_profile_group(ui, data));
    }
    if !profiles.is_empty() {
        children.push(profile_list(ui, data, profiles));
    }
    if !profiles.is_empty() {
        children.push(room_defaults(ui, data, profiles));
    }
    nodes::column(18, children)
}

fn empty_state() -> UiNode {
    let new = Action::new(ID, "profiles-new-empty", SERVICE, ACTION_NEW)
        .icon("plus")
        .label("New profile")
        .build();
    nodes::group(
        nodes::group_heading("PROFILES"),
        vec![nodes::list_row(Row {
            id: "profiles-empty".to_owned(),
            icon: "sliders-horizontal".to_owned(),
            title: "No profiles yet".to_owned(),
            badge: None,
            subtitle: "Make one for each model you want sessions to run on, such as a careful one and a cheap one.".to_owned(),
            detail: None,
            muted_icon: true,
            expanded: false,
            action: None,
            trailing: Some(new),
            panel: None,
        })],
    )
}

fn toolbar(ui: &UiState) -> UiNode {
    let search = UiNode::TextInput {
        field_id: format!("profiles_search_{}", ui.search_generation),
        placeholder: "Search by name, model or provider, then Enter".to_owned(),
        value: ui.query.clone(),
        icon: Some("search".to_owned()),
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some(ACTION_SEARCH.to_owned()),
    };
    let mut items = vec![nodes::grow(search)];
    if !ui.query.is_empty() {
        items.push(
            Action::new(ID, "profiles-search-clear", SERVICE, ACTION_SEARCH)
                .label("Clear")
                .variant(ButtonVariant::Ghost)
                .payload(json!({ "value": "" }))
                .build(),
        );
    }
    items.push(
        Action::new(ID, "profiles-new", SERVICE, ACTION_NEW)
            .icon("plus")
            .label("New profile")
            .build(),
    );
    nodes::justify_row(8, Justify::Between, items)
}

fn new_profile_group(ui: &UiState, data: &Data) -> UiNode {
    let panel = ui
        .editor
        .as_ref()
        .map(|editor| editor_panel(editor, None, data));
    nodes::group(
        nodes::group_heading("NEW PROFILE"),
        vec![nodes::list_row(Row {
            id: "profiles-new-row".to_owned(),
            icon: "plus".to_owned(),
            title: "New profile".to_owned(),
            badge: None,
            subtitle: "Name it, then choose where it runs and on which model.".to_owned(),
            detail: None,
            muted_icon: true,
            expanded: true,
            action: Some((ACTION_CLOSE, json!({}))),
            trailing: None,
            panel,
        })],
    )
}

fn matches(profile: &Profile, query: &str, presets: &[ProviderPreset]) -> bool {
    let query = query.to_lowercase();
    [
        profile.name.as_str(),
        profile.model.as_str(),
        profile.description.as_str(),
        provider_label(profile, presets).as_str(),
    ]
    .iter()
    .any(|text| text.to_lowercase().contains(&query))
}

fn profile_list(ui: &UiState, data: &Data, profiles: &[Profile]) -> UiNode {
    let query = ui.query.trim();
    let found: Vec<&Profile> = profiles
        .iter()
        .filter(|profile| query.is_empty() || matches(profile, query, &data.presets))
        .collect();
    let label = if query.is_empty() {
        format!("PROFILES · {}", count(profiles.len()))
    } else {
        format!("{} OF {} MATCH", count(found.len()), count(profiles.len()))
    };
    if found.is_empty() {
        return nodes::column(
            8,
            vec![
                nodes::bold(label, TextSize::Xs, UiTone::Muted),
                nodes::text(
                    format!("No profile matches “{query}”."),
                    TextSize::Sm,
                    UiTone::Muted,
                ),
            ],
        );
    }
    let rows = found
        .iter()
        .take(SHOWN)
        .map(|profile| nodes::list_row(profile_row(ui, data, profile)))
        .collect();
    let mut children = vec![nodes::group(nodes::group_heading(&label), rows)];
    if found.len() > SHOWN {
        children.push(nodes::text(
            format!(
                "Showing the first {SHOWN} of {}. Search to find the rest.",
                count(found.len())
            ),
            TextSize::Xs,
            UiTone::Muted,
        ));
    }
    nodes::column(8, children)
}

fn profile_row(ui: &UiState, data: &Data, profile: &Profile) -> Row {
    let editor = ui
        .editor
        .as_ref()
        .filter(|editor| editor.existing.as_deref() == Some(profile.name.as_str()));
    let r = profile.ratings;
    let unrated = [r.taste, r.diagnostics, r.intelligence, r.cost] == [0; 4];
    Row {
        id: format!("profile-{}", profile.name),
        icon: provider_icon(profile, &data.presets),
        title: profile.name.clone(),
        badge: unrated.then(|| ("Not rated".to_owned(), UiTone::Muted)),
        subtitle: subtitle(profile, &data.presets),
        detail: (!profile.description.is_empty()).then(|| profile.description.clone()),
        muted_icon: false,
        expanded: editor.is_some(),
        action: Some((ACTION_OPEN, json!({ "name": &profile.name }))),
        trailing: None,
        panel: editor.map(|editor| editor_panel(editor, Some(profile), data)),
    }
}

pub(crate) fn provider_label(profile: &Profile, presets: &[ProviderPreset]) -> String {
    choice_label(profile.route, &profile.provider, presets)
}

fn subtitle(profile: &Profile, presets: &[ProviderPreset]) -> String {
    let route = match profile.route {
        Route::Accounts => "account",
        Route::ApiKey => "API key",
    };
    format!(
        "{} · {} · {route}",
        provider_label(profile, presets),
        profile.model
    )
}

fn provider_icon(profile: &Profile, presets: &[ProviderPreset]) -> String {
    match (profile.route, profile.provider.as_str()) {
        (Route::Accounts, "openai") => "message-circle".to_owned(),
        (Route::Accounts, _) => "sparkles".to_owned(),
        (Route::ApiKey, id) => presets
            .iter()
            .find(|preset| preset.id == id)
            .and_then(|preset| preset.icon.clone())
            .unwrap_or_else(|| "plug".to_owned()),
    }
}

fn room_defaults(ui: &UiState, data: &Data, profiles: &[Profile]) -> UiNode {
    let mut rows = vec![nodes::list_row(host_row(data, profiles))];
    rows.extend(
        data.rooms
            .iter()
            .map(|room| nodes::list_row(room_row(room, data.host_default.as_deref(), profiles))),
    );
    let mut children = vec![
        nodes::group(nodes::group_heading("ROOM DEFAULTS"), rows),
        nodes::text(
            "Sessions you start without a profile run on their room's default, or the host's when the room has none.",
            TextSize::Xs,
            UiTone::Muted,
        ),
    ];
    if let Some(error) = &ui.room_error {
        children.push(nodes::text(error.as_str(), TextSize::Xs, UiTone::Danger));
    }
    nodes::column(8, children)
}

struct Picker<'a> {
    id: String,
    room_id: Option<&'a str>,
    none_label: &'a str,
    current: Option<&'a str>,
    shown: &'a str,
}

fn picker(spec: Picker<'_>, profiles: &[Profile]) -> UiNode {
    let action = if spec.room_id.is_some() {
        ACTION_ROOM_DEFAULT
    } else {
        ACTION_HOST_DEFAULT
    };
    let payload = |profile: Option<&str>| match spec.room_id {
        Some(room_id) => json!({ "room_id": room_id, "profile": profile }),
        None => json!({ "profile": profile }),
    };
    let mut none = MenuItem::new(
        format!("{}-none", spec.id),
        spec.none_label,
        ID,
        SERVICE,
        action,
    )
    .payload(payload(None))
    .build();
    none.active = spec.current.is_none();
    let mut items = vec![none];
    for profile in profiles {
        let mut item = MenuItem::new(
            format!("{}-{}", spec.id, profile.name),
            &profile.name,
            ID,
            SERVICE,
            action,
        )
        .payload(payload(Some(&profile.name)))
        .build();
        item.subtitle = Some(profile.model.clone());
        item.active = spec.current == Some(profile.name.as_str());
        items.push(item);
    }
    Dropdown::new(&spec.id, spec.shown).items(items).build()
}

fn host_row(data: &Data, profiles: &[Profile]) -> Row {
    let current = data.host_default.as_deref();
    let inheriting: Vec<&str> = data
        .rooms
        .iter()
        .filter(|room| room.default.is_none())
        .map(|room| room.name.as_str())
        .collect();
    let subtitle = match (current, inheriting.len()) {
        (None, _) => "Not set: a room without its own default has none".to_owned(),
        (Some(_), 0) => "Every room has its own default".to_owned(),
        (Some(_), _) => format!("Used by {}", names(&inheriting)),
    };
    let spec = Picker {
        id: "host-default".to_owned(),
        room_id: None,
        none_label: "Not set",
        current,
        shown: current.unwrap_or("Not set"),
    };
    Row {
        id: "host-default-row".to_owned(),
        icon: "server".to_owned(),
        title: "Host default".to_owned(),
        badge: None,
        subtitle,
        detail: None,
        muted_icon: current.is_none(),
        expanded: false,
        action: None,
        trailing: Some(picker(spec, profiles)),
        panel: None,
    }
}

fn names(list: &[&str]) -> String {
    const LISTED: usize = 4;
    if list.len() <= LISTED {
        return list.join(", ");
    }
    format!(
        "{} and {} more",
        list[..LISTED].join(", "),
        count(list.len() - LISTED)
    )
}

fn room_row(room: &RoomRow, host_default: Option<&str>, profiles: &[Profile]) -> Row {
    let own = room.default.as_deref();
    let none_label = match host_default {
        Some(name) => format!("Host default ({name})"),
        None => "No default".to_owned(),
    };
    let (subtitle, shown) = match (own, host_default) {
        (Some(name), _) => ("Its own default", name),
        (None, Some(_)) => ("Uses the host default", none_label.as_str()),
        (None, None) => ("No default profile", "No default"),
    };
    let spec = Picker {
        id: format!("room-default-{}", room.id),
        room_id: Some(&room.id),
        none_label: &none_label,
        current: own,
        shown,
    };
    Row {
        id: format!("room-{}", room.id),
        icon: "users".to_owned(),
        title: room.name.clone(),
        badge: room.paused.then(|| ("Paused".to_owned(), UiTone::Muted)),
        subtitle: subtitle.to_owned(),
        detail: None,
        muted_icon: false,
        expanded: false,
        action: None,
        trailing: Some(picker(spec, profiles)),
        panel: None,
    }
}

pub(crate) fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
