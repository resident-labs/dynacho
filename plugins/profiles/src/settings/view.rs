use nacho_contracts::ui::{ButtonVariant, Justify, TextSize, UiNode, UiTone};
use serde_json::json;

use super::editor::{choice_label, editor_panel};
use super::nodes::{self, Action, Row};
use super::{ACTION_CLOSE, ACTION_NEW, ACTION_OPEN, ACTION_SEARCH, Data, UiState};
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

fn matches(profile: &Profile, query: &str, data: &Data) -> bool {
    let query = query.to_lowercase();
    [
        profile.name.as_str(),
        profile.model.as_str(),
        profile.description.as_str(),
        provider_label(profile, data).as_str(),
    ]
    .iter()
    .any(|text| text.to_lowercase().contains(&query))
}

fn profile_list(ui: &UiState, data: &Data, profiles: &[Profile]) -> UiNode {
    let query = ui.query.trim();
    let found: Vec<&Profile> = profiles
        .iter()
        .filter(|profile| query.is_empty() || matches(profile, query, data))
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
        icon: provider_icon(profile, data),
        title: profile.name.clone(),
        badge: unrated.then(|| ("Not rated".to_owned(), UiTone::Muted)),
        subtitle: subtitle(profile, data),
        detail: (!profile.description.is_empty()).then(|| profile.description.clone()),
        muted_icon: false,
        expanded: editor.is_some(),
        action: Some((ACTION_OPEN, json!({ "name": &profile.name }))),
        trailing: None,
        panel: editor.map(|editor| editor_panel(editor, Some(profile), data)),
    }
}

pub(crate) fn provider_label(profile: &Profile, data: &Data) -> String {
    choice_label(profile.route, &profile.provider, data)
}

fn subtitle(profile: &Profile, data: &Data) -> String {
    let route = match profile.route {
        Route::Accounts => "account",
        Route::ApiKey => "API key",
    };
    format!(
        "{} · {} · {route}",
        provider_label(profile, data),
        profile.model
    )
}

fn provider_icon(profile: &Profile, data: &Data) -> String {
    match profile.route {
        Route::Accounts => data
            .account_providers
            .iter()
            .find(|account| account.id == profile.provider)
            .map(|account| account.icon.clone())
            .filter(|icon| !icon.is_empty())
            .unwrap_or_else(|| "sparkles".to_owned()),
        Route::ApiKey => data
            .presets
            .iter()
            .find(|preset| preset.id == profile.provider)
            .and_then(|preset| preset.icon.clone())
            .unwrap_or_else(|| "plug".to_owned()),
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
