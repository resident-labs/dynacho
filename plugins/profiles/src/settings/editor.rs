use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::ui::{ButtonVariant, DropdownItem, Justify, TextSize, UiNode, UiTone};
use serde_json::json;

use super::nodes::{self, Action, Dropdown, MenuItem};
use super::{
    ACTION_CLOSE, ACTION_DELETE, ACTION_DELETE_ASK, ACTION_DELETE_KEEP, ACTION_PROVIDER,
    ACTION_SAVE, ACTION_THINKING, Data, Editor, Field, field_id,
};
use crate::manifest::{ID, SERVICE};
use crate::models::Profile;

pub(crate) const RATINGS: [(&str, &str); 4] = [
    ("taste", "Taste"),
    ("diagnostics", "Diagnostics"),
    ("intelligence", "Intelligence"),
    ("cost", "Thrift"),
];

const THINKING: [(Option<ReasoningEffort>, &str); 6] = [
    (None, "Model default"),
    (Some(ReasoningEffort::Off), "Off"),
    (Some(ReasoningEffort::Low), "Low"),
    (Some(ReasoningEffort::Medium), "Medium"),
    (Some(ReasoningEffort::High), "High"),
    (Some(ReasoningEffort::Extra), "Extra high"),
];

pub(crate) fn choice_label(provider: &str, data: &Data) -> String {
    data.account_providers
        .iter()
        .find(|account| account.id == provider)
        .map_or_else(|| provider.to_owned(), |account| account.name.clone())
}

pub(crate) fn editor_panel(editor: &Editor, profile: Option<&Profile>, data: &Data) -> UiNode {
    let g = editor.generation;
    let error = |field: Field| field_error(editor, field);
    let mut children = Vec::new();
    if profile.is_none() {
        children.push(nodes::field_group(
            "Name",
            Some("Letters, digits, '-', '_' or '.'"),
            nodes::text_input(&field_id("name", g), "e.g. careful-reviewer", ""),
            error(Field::Name),
        ));
    }
    children.push(nodes::field_group(
        "Description",
        Some("Optional"),
        nodes::text_input(
            &field_id("description", g),
            "What it's good at, for agents choosing a profile",
            profile.map_or("", |p| p.description.as_str()),
        ),
        None,
    ));
    children.push(provider_field(editor, data, error(Field::Provider)));
    children.push(nodes::field_group(
        "Model",
        None,
        nodes::text_input(
            &field_id("model", g),
            "The model's ID",
            profile.map_or("", |p| p.model.as_str()),
        ),
        error(Field::Model),
    ));
    children.push(thinking_field(editor));
    children.push(ratings_field(editor, profile, error(Field::Ratings)));
    if let Some(message) = error(Field::Form) {
        children.push(nodes::text(message, TextSize::Xs, UiTone::Danger));
    }
    children.push(match profile {
        Some(profile) if editor.confirming => confirm_delete(editor, profile),
        _ => footer(editor),
    });
    nodes::panel(children)
}

fn field_error(editor: &Editor, field: Field) -> Option<&str> {
    editor
        .error
        .as_ref()
        .filter(|(at, _)| *at == field)
        .map(|(_, message)| message.as_str())
}

fn provider_field(editor: &Editor, data: &Data, error: Option<&str>) -> UiNode {
    let g = editor.generation;
    let items: Vec<DropdownItem> = data
        .account_providers
        .iter()
        .map(|account| choice_item(g, editor, &account.id, &account.name))
        .collect();
    let (label, hint) = match &editor.provider {
        Some(provider) => {
            let name = choice_label(provider, data);
            let hint = format!("Runs on your {name} account");
            (name, hint)
        }
        None => ("Choose a provider".to_owned(), String::new()),
    };
    let picker = Dropdown::new(&format!("profile-provider-{g}"), &label)
        .items(items)
        .build();
    nodes::field_group(
        "Provider",
        (!hint.is_empty()).then_some(hint.as_str()),
        nodes::row(0, vec![picker]),
        error,
    )
}

fn choice_item(g: u64, editor: &Editor, provider: &str, label: &str) -> DropdownItem {
    let mut item = MenuItem::new(
        format!("profile-provider-{g}-{provider}"),
        label,
        ID,
        SERVICE,
        ACTION_PROVIDER,
    )
    .payload(json!({ "generation": g, "provider": provider }))
    .build();
    item.active = editor.provider.as_deref() == Some(provider);
    item
}

fn thinking_field(editor: &Editor) -> UiNode {
    let g = editor.generation;
    let items = THINKING
        .iter()
        .map(|(level, label)| {
            let mut item = MenuItem::new(
                format!("profile-thinking-{g}-{label}"),
                *label,
                ID,
                SERVICE,
                ACTION_THINKING,
            )
            .payload(json!({ "generation": g, "thinking": level }))
            .build();
            item.active = editor.thinking == *level;
            item
        })
        .collect();
    let label = THINKING
        .iter()
        .find(|(level, _)| *level == editor.thinking)
        .map_or("Model default", |(_, label)| *label);
    nodes::field_group(
        "Thinking",
        None,
        nodes::row(
            0,
            vec![
                Dropdown::new(&format!("profile-thinking-{g}"), label)
                    .items(items)
                    .build(),
            ],
        ),
        None,
    )
}

fn ratings_field(editor: &Editor, profile: Option<&Profile>, error: Option<&str>) -> UiNode {
    let g = editor.generation;
    let ratings = profile.map(|p| p.ratings).unwrap_or_default();
    let values = [
        ratings.taste,
        ratings.diagnostics,
        ratings.intelligence,
        ratings.cost,
    ];
    let inputs = RATINGS
        .iter()
        .zip(values)
        .map(|((kind, label), value)| {
            let shown = if value == 0 {
                String::new()
            } else {
                value.to_string()
            };
            nodes::grow(nodes::column(
                4,
                vec![
                    nodes::text(*label, TextSize::Xs, UiTone::Muted),
                    nodes::text_input(&field_id(kind, g), "–", &shown),
                ],
            ))
        })
        .collect();
    let heading = nodes::column(
        2,
        vec![
            nodes::bold("Ratings", TextSize::Xs, UiTone::Default),
            nodes::text(
                "1 to 10, higher is better. Empty means not rated. Thrift: higher is cheaper.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    let mut children = vec![heading, nodes::row(8, inputs)];
    if let Some(error) = error {
        children.push(nodes::text(error, TextSize::Xs, UiTone::Danger));
    }
    nodes::column(10, children)
}

pub(crate) fn form_fields(editor: &Editor) -> Vec<String> {
    let g = editor.generation;
    let mut kinds = vec!["description", "model"];
    if editor.existing.is_none() {
        kinds.push("name");
    }
    kinds.extend(RATINGS.iter().map(|(kind, _)| *kind));
    kinds.into_iter().map(|kind| field_id(kind, g)).collect()
}

fn footer(editor: &Editor) -> UiNode {
    let g = editor.generation;
    let save_label = if editor.existing.is_some() {
        "Save"
    } else {
        "Create profile"
    };
    let save = Action::new(ID, &format!("profile-save-{g}"), SERVICE, ACTION_SAVE)
        .label(save_label)
        .variant(ButtonVariant::Primary)
        .payload(json!({ "generation": g }))
        .fields(form_fields(editor))
        .build();
    let cancel = Action::new(ID, &format!("profile-cancel-{g}"), SERVICE, ACTION_CLOSE)
        .label("Cancel")
        .variant(ButtonVariant::Ghost)
        .build();
    let mut left = vec![save, cancel];
    if editor.saved {
        left.push(nodes::text("Saved.", TextSize::Xs, UiTone::Success));
    }
    let mut items = vec![nodes::row(8, left)];
    if editor.existing.is_some() {
        items.push(
            Action::new(
                ID,
                &format!("profile-delete-ask-{g}"),
                SERVICE,
                ACTION_DELETE_ASK,
            )
            .icon("trash")
            .label("Delete")
            .variant(ButtonVariant::Danger)
            .payload(json!({ "generation": g }))
            .build(),
        );
    }
    nodes::justify_row(8, Justify::Between, items)
}

fn confirm_delete(editor: &Editor, profile: &Profile) -> UiNode {
    let g = editor.generation;
    let message = format!("Delete {}? This can't be undone.", profile.name);
    let delete = Action::new(ID, &format!("profile-delete-{g}"), SERVICE, ACTION_DELETE)
        .icon("trash")
        .label("Delete profile")
        .variant(ButtonVariant::Danger)
        .payload(json!({ "generation": g }))
        .build();
    let keep = Action::new(
        ID,
        &format!("profile-delete-keep-{g}"),
        SERVICE,
        ACTION_DELETE_KEEP,
    )
    .label("Keep it")
    .variant(ButtonVariant::Ghost)
    .build();
    nodes::column(
        10,
        vec![
            nodes::text(message, TextSize::Sm, UiTone::Default),
            nodes::row(8, vec![delete, keep]),
        ],
    )
}
