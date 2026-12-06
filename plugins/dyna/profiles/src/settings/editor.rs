use dyna_accounts_contracts::ModelOption;
use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, DropdownItem, DropdownSearch, Justify, NodeStyle, TextSize,
    UiActionTarget, UiNode, UiTone,
};
use serde_json::json;

use super::nodes::{self, Action, Dropdown, MenuItem, field_group};
use super::{
    ACTION_CLOSE, ACTION_CODEMODE_ONLY, ACTION_DELETE, ACTION_DELETE_ASK, ACTION_DELETE_KEEP,
    ACTION_MODEL, ACTION_PROVIDER, ACTION_SAVE, ACTION_THINKING, CodemodeSupport, Data, Editor,
    EditorStatus, Field, codemode_support, field_id,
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
        children.push(field_group(
            "Name",
            Some("Letters, digits, '-', '_' or '.'"),
            nodes::text_input(&field_id("name", g), "e.g. careful-reviewer", ""),
            error(Field::Name),
        ));
    }
    children.push(field_group(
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
    children.push(model_field(editor, data, error(Field::Model)));
    children.push(thinking_field(editor));
    if let Some(support) = codemode_support(editor.provider.as_deref(), &data.account_providers) {
        children.push(codemode_only_field(editor, Some(support)));
    } else if editor.codemode_only {
        children.push(codemode_only_field(editor, None));
    }
    children.push(ratings_field(editor, profile, error(Field::Ratings)));
    if let Some(message) = error(Field::Form) {
        children.push(nodes::text(message, TextSize::Xs, UiTone::Danger));
    }
    children.push(match profile {
        Some(profile) if editor.status == EditorStatus::ConfirmingDelete => {
            confirm_delete(editor, profile)
        }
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
    field_group(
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

fn model_field(editor: &Editor, data: &Data, error: Option<&str>) -> UiNode {
    let g = editor.generation;
    let provider_key = editor.provider.as_deref().unwrap_or("none");
    let items = data
        .models
        .iter()
        .map(|option| model_item(g, editor, option))
        .collect();
    let matched = data.models.iter().find(|option| option.id == editor.model);
    let label = if editor.model.is_empty() {
        "Choose a model"
    } else if let Some(option) = matched {
        option.label.as_deref().unwrap_or(&option.id)
    } else {
        editor.model.as_str()
    };
    let hint = if data.models.is_empty() {
        Some("No list from this provider; type the model ID")
    } else if !editor.model.is_empty() && matched.is_none() {
        Some("Not in the list")
    } else {
        None
    };
    let custom_action = UiActionTarget {
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_MODEL.to_owned(),
        payload: json!({ "generation": g }),
    };
    let picker = Dropdown::new(&format!("profile-model-{g}-{provider_key}"), label)
        .search(DropdownSearch::Always)
        .custom_action(Some(custom_action))
        .items(items)
        .build();
    field_group("Model", hint, nodes::row(0, vec![picker]), error)
}

fn model_item(g: u64, editor: &Editor, option: &ModelOption) -> DropdownItem {
    let label = option.label.as_deref().unwrap_or(&option.id);
    let mut builder = MenuItem::new(
        format!("profile-model-{g}-{}", option.id),
        label,
        ID,
        SERVICE,
        ACTION_MODEL,
    )
    .value(option.id.clone())
    .payload(json!({ "generation": g, "model": option.id }));
    if option.label.as_deref().is_some_and(|l| l != option.id) {
        builder = builder.subtitle(option.id.clone());
    }
    let mut item = builder.build();
    item.active = option.id == editor.model;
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
    field_group(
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

const NATIVE_CODEMODE_COPY: &str = "The model gets only code_exec and calls other tools from a script. Needs a supported Linux session box; the turn won't start when none is available.";
const CLI_CODEMODE_COPY: &str = "Dyna exposes only code_exec through the CLI bridge; scripts call the other Dyna tools. Needs a supported Linux session box; the turn won't start when none is available.";
const UNSUPPORTED_CODEMODE_COPY: &str = "This provider does not support codemode-only mode; turns fail closed (codemode_unsupported_provider) until you turn it off.";

fn codemode_only_field(editor: &Editor, support: Option<CodemodeSupport>) -> UiNode {
    let g = editor.generation;
    let description = match support {
        Some(CodemodeSupport::Native) => NATIVE_CODEMODE_COPY,
        Some(CodemodeSupport::Cli) => CLI_CODEMODE_COPY,
        None => UNSUPPORTED_CODEMODE_COPY,
    };
    let copy = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Codemode only", TextSize::Xs, UiTone::Default),
            nodes::text(description, TextSize::Xs, UiTone::Muted),
        ],
    );
    let toggle = UiNode::ToggleSwitch {
        id: format!("profile-codemode-only-{g}"),
        label: None,
        checked: editor.codemode_only,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_CODEMODE_ONLY.to_owned(),
        payload: json!({ "generation": g, "checked": !editor.codemode_only }),
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            ..NodeStyle::default()
        },
        vec![copy, toggle],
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
            nodes::column(
                4,
                vec![
                    nodes::text(*label, TextSize::Xs, UiTone::Muted),
                    nodes::text_input(&field_id(kind, g), "–", &shown),
                ],
            )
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
    let grid = UiNode::Grid {
        columns: 2,
        gap: 8,
        children: inputs,
    };
    let mut children = vec![heading, grid];
    if let Some(error) = error {
        children.push(nodes::text(error, TextSize::Xs, UiTone::Danger));
    }
    nodes::column(10, children)
}

pub(crate) fn form_fields(editor: &Editor) -> Vec<String> {
    let g = editor.generation;
    let mut kinds = vec!["description"];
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
    let mut items = vec![save, cancel];
    if editor.status == EditorStatus::Saved {
        items.push(nodes::text("Saved.", TextSize::Xs, UiTone::Success));
    }
    if editor.existing.is_some() {
        items.push(UiNode::Spacer);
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
    nodes::row(8, items)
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
