use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::providers::{KeySource, ProviderPreset};
use nacho_contracts::ui::{ButtonVariant, DropdownItem, Justify, TextSize, UiNode, UiTone};
use serde_json::json;

use super::nodes::{self, Action};
use super::{
    ACTION_CLOSE, ACTION_DELETE, ACTION_DELETE_ASK, ACTION_DELETE_KEEP, ACTION_PROVIDER,
    ACTION_SAVE, ACTION_THINKING, Choice, Data, Editor, Field, field_id,
};
use crate::models::{Profile, Route};

pub(crate) const RATINGS: [(&str, &str); 4] = [
    ("taste", "Taste"),
    ("diagnostics", "Diagnostics"),
    ("intelligence", "Intelligence"),
    ("cost", "Thrift"),
];

const ACCOUNT_VENDORS: [(&str, &str); 2] = [("anthropic", "Claude"), ("openai", "ChatGPT")];

const THINKING: [(Option<ReasoningEffort>, &str); 6] = [
    (None, "Model default"),
    (Some(ReasoningEffort::Off), "Off"),
    (Some(ReasoningEffort::Low), "Low"),
    (Some(ReasoningEffort::Medium), "Medium"),
    (Some(ReasoningEffort::High), "High"),
    (Some(ReasoningEffort::Extra), "Extra high"),
];

pub(crate) fn choice_label(route: Route, provider: &str, presets: &[ProviderPreset]) -> String {
    match route {
        Route::Accounts => ACCOUNT_VENDORS
            .iter()
            .find(|(id, _)| *id == provider)
            .map_or_else(|| provider.to_owned(), |(_, label)| (*label).to_owned()),
        Route::ApiKey => presets
            .iter()
            .find(|preset| preset.id == provider)
            .map_or_else(|| provider.to_owned(), |preset| preset.label.clone()),
    }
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
    children.push(provider_field(
        editor,
        &data.presets,
        error(Field::Provider),
    ));
    children.push(nodes::field_group(
        "Model",
        None,
        nodes::text_input(
            &field_id("model", g),
            &model_placeholder(editor, &data.presets),
            profile.map_or("", |p| p.model.as_str()),
        ),
        error(Field::Model),
    ));
    children.push(thinking_field(editor));
    children.push(ratings_field(editor, profile, error(Field::Ratings)));
    children.push(cap_field(editor, profile, error(Field::Cap)));
    if let Some(message) = error(Field::Form) {
        children.push(nodes::text(message, TextSize::Xs, UiTone::Danger));
    }
    children.push(match profile {
        Some(profile) if editor.confirming => confirm_delete(editor, profile, data),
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

fn cap_field(editor: &Editor, profile: Option<&Profile>, error: Option<&str>) -> UiNode {
    let value = profile
        .and_then(|p| p.max_concurrent)
        .map(|cap| cap.to_string())
        .unwrap_or_default();
    nodes::field_group(
        "At most at once",
        Some("Agents see it as a cap. Empty is no limit."),
        nodes::text_input(&field_id("cap", editor.generation), "No limit", &value),
        error,
    )
}

fn provider_field(editor: &Editor, presets: &[ProviderPreset], error: Option<&str>) -> UiNode {
    let g = editor.generation;
    let mut items: Vec<DropdownItem> = ACCOUNT_VENDORS
        .iter()
        .map(|(id, label)| {
            choice_item(
                g,
                editor,
                Choice {
                    route: Route::Accounts,
                    provider: (*id).to_owned(),
                },
                label,
                "Accounts",
            )
        })
        .collect();
    for preset in presets
        .iter()
        .filter(|preset| preset.key_source != KeySource::Missing)
    {
        let choice = Choice {
            route: Route::ApiKey,
            provider: preset.id.clone(),
        };
        items.push(choice_item(g, editor, choice, &preset.label, "API keys"));
    }
    let (label, hint) = match &editor.choice {
        Some(choice) => {
            let name = choice_label(choice.route, &choice.provider, presets);
            let hint = match choice.route {
                Route::Accounts => format!("Runs on your {name} account"),
                Route::ApiKey => format!("Runs on your {name} API key"),
            };
            (name, hint)
        }
        None => ("Choose a provider".to_owned(), String::new()),
    };
    let picker = nodes::dropdown(&format!("profile-provider-{g}"), &label, items);
    nodes::field_group(
        "Provider",
        (!hint.is_empty()).then_some(hint.as_str()),
        nodes::row(0, vec![picker]),
        error,
    )
}

fn choice_item(g: u64, editor: &Editor, choice: Choice, label: &str, group: &str) -> DropdownItem {
    let route = match choice.route {
        Route::Accounts => "accounts",
        Route::ApiKey => "api_key",
    };
    let mut item = nodes::dropdown_item(
        format!("profile-provider-{g}-{route}-{}", choice.provider),
        label.to_owned(),
        ACTION_PROVIDER,
        json!({ "generation": g, "route": route, "provider": &choice.provider }),
    );
    item.group = Some(group.to_owned());
    item.active = editor.choice.as_ref() == Some(&choice);
    item
}

fn model_placeholder(editor: &Editor, presets: &[ProviderPreset]) -> String {
    editor
        .choice
        .as_ref()
        .filter(|choice| choice.route == Route::ApiKey)
        .and_then(|choice| presets.iter().find(|preset| preset.id == choice.provider))
        .and_then(|preset| preset.models.first())
        .map_or_else(
            || "The model's ID".to_owned(),
            |model| format!("e.g. {model}"),
        )
}

fn thinking_field(editor: &Editor) -> UiNode {
    let g = editor.generation;
    let items = THINKING
        .iter()
        .map(|(level, label)| {
            let mut item = nodes::dropdown_item(
                format!("profile-thinking-{g}-{label}"),
                (*label).to_owned(),
                ACTION_THINKING,
                json!({ "generation": g, "thinking": level }),
            );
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
            vec![nodes::dropdown(
                &format!("profile-thinking-{g}"),
                label,
                items,
            )],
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
    nodes::field_group(
        "Ratings",
        Some("1 to 10, higher is better; empty is not rated. Thrift: higher is cheaper."),
        nodes::row(8, inputs),
        error,
    )
}

pub(crate) fn form_fields(editor: &Editor) -> Vec<String> {
    let g = editor.generation;
    let mut kinds = vec!["description", "model", "cap"];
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
    let save = Action::new(&format!("profile-save-{g}"), ACTION_SAVE)
        .label(save_label)
        .variant(ButtonVariant::Primary)
        .payload(json!({ "generation": g }))
        .fields(form_fields(editor))
        .build();
    let cancel = Action::new(&format!("profile-cancel-{g}"), ACTION_CLOSE)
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
            Action::new(&format!("profile-delete-ask-{g}"), ACTION_DELETE_ASK)
                .icon("trash")
                .label("Delete")
                .variant(ButtonVariant::Danger)
                .payload(json!({ "generation": g }))
                .build(),
        );
    }
    nodes::justify_row(8, Justify::Between, items)
}

fn confirm_delete(editor: &Editor, profile: &Profile, data: &Data) -> UiNode {
    let g = editor.generation;
    let rooms: Vec<&str> = data
        .rooms
        .iter()
        .filter(|room| room.default.as_deref() == Some(profile.name.as_str()))
        .map(|room| room.name.as_str())
        .collect();
    let mut message = format!("Delete {}? This can't be undone.", profile.name);
    if !rooms.is_empty() {
        message.push_str(&format!(
            " It's the default of {}, which will need a new one.",
            rooms.join(", ")
        ));
    }
    let delete = Action::new(&format!("profile-delete-{g}"), ACTION_DELETE)
        .icon("trash")
        .label("Delete profile")
        .variant(ButtonVariant::Danger)
        .payload(json!({ "generation": g }))
        .build();
    let keep = Action::new(&format!("profile-delete-keep-{g}"), ACTION_DELETE_KEEP)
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
