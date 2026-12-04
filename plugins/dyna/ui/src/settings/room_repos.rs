use std::collections::BTreeMap;

use dyna_ui_nodes::{self as nodes, Action, field_group};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiActionRes,
    UiNode, UiTone,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{emit_selection_updated, invalid_action};
use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::repos::{self, RoomRepo};
use crate::store;

pub(crate) const ACTION_ADD: &str = "ui.add_room_repo";
pub(crate) const ACTION_SET_PR_EVENTS: &str = "ui.set_room_repo_pr_events";
pub(crate) const ACTION_REMOVE: &str = "ui.remove_room_repo";

const STATE_KEY: &str = "settings_room_repos";
const REPOS_HELPER: &str = "Sessions check out these repositories. Turn on PR events to watch pull request updates for this room.";

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct RepoUiState {
    #[serde(default)]
    room_id: String,
    #[serde(default)]
    form: u32,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
struct AddRepoPayload {
    room_id: String,
    #[serde(default)]
    fields: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct SetPrEventsPayload {
    room_id: String,
    repo: String,
    checked: bool,
}

#[derive(Deserialize)]
struct RemoveRepoPayload {
    room_id: String,
    repo: String,
}

fn repo_field(room_id: &str, form: u32) -> String {
    format!("dyna.ui.settings.room-repo.{room_id}.{form}")
}

fn form_for(state: &RepoUiState, room_id: &str) -> u32 {
    if state.room_id == room_id {
        state.form
    } else {
        0
    }
}

fn error_for<'a>(state: &'a RepoUiState, room_id: &str) -> Option<&'a str> {
    (state.room_id == room_id && !state.error.is_empty()).then_some(state.error.as_str())
}

pub(crate) async fn load_state<H: Host + ?Sized>(host: &H) -> RepoUiState {
    store::get::<_, RepoUiState>(host, STATE_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub(crate) async fn clear_error<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let mut state = load_state(host).await;
    if !state.error.is_empty() {
        state.error.clear();
        store::put(host, STATE_KEY, &state).await?;
    }
    Ok(())
}

pub(crate) fn section(
    room_id: &str,
    repos: Result<&[RoomRepo], &HostError>,
    ui: &RepoUiState,
) -> UiNode {
    let mut children = vec![nodes::text(REPOS_HELPER, TextSize::Xs, UiTone::Muted)];
    match repos {
        Ok([]) => children.push(nodes::text(
            "No repositories linked to this room yet.",
            TextSize::Xs,
            UiTone::Muted,
        )),
        Ok(list) => children.push(repo_list(room_id, list)),
        Err(err) => children.push(nodes::text(
            format!("Couldn't load repositories: {}", err.message),
            TextSize::Xs,
            UiTone::Danger,
        )),
    }
    children.push(add_row(room_id, form_for(ui, room_id)));
    field_group(
        "Repositories",
        None,
        nodes::column(8, children),
        error_for(ui, room_id),
    )
}

fn repo_list(room_id: &str, repos: &[RoomRepo]) -> UiNode {
    let mut rows = Vec::new();
    for (idx, repo) in repos.iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(repo_row(room_id, repo));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        rows,
    )
}

fn repo_row(room_id: &str, repo: &RoomRepo) -> UiNode {
    let label = nodes::boxed(
        NodeStyle {
            max_width: Some(360),
            ..NodeStyle::default()
        },
        vec![nodes::bold(repo.repo.as_str(), TextSize::Sm, UiTone::Default)],
    );
    let toggle = UiNode::ToggleSwitch {
        id: format!("dyna.ui.settings.room-repo-pr.{room_id}.{}", repo.repo),
        label: None,
        checked: repo.pr_events,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_SET_PR_EVENTS.to_owned(),
        payload: json!({ "room_id": room_id, "repo": repo.repo }),
    };
    let pr_events = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![nodes::text("PR events", TextSize::Xs, UiTone::Muted), toggle],
    );
    let remove_id = format!("dyna.ui.settings.room-repo-remove.{room_id}.{}", repo.repo);
    let remove = Action::new(ID, &remove_id, SERVICE, ACTION_REMOVE)
        .icon("trash")
        .tooltip("Remove repository")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "room_id": room_id, "repo": repo.repo }))
        .build();
    let controls = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![pr_events, remove],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(12),
            padding_y: Some(10),
            ..NodeStyle::default()
        },
        vec![label, controls],
    )
}

fn add_row(room_id: &str, form: u32) -> UiNode {
    let field = repo_field(room_id, form);
    let input = nodes::grow(UiNode::TextInput {
        field_id: field.clone(),
        placeholder: "owner/name".to_owned(),
        value: String::new(),
        icon: None,
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: None,
    });
    let add = Action::new(
        ID,
        &format!("dyna.ui.settings.room-repo-add.{room_id}"),
        SERVICE,
        ACTION_ADD,
    )
    .label("Add")
    .variant(ButtonVariant::Secondary)
    .payload(json!({ "room_id": room_id }))
    .fields([&field])
    .build();
    nodes::row(8, vec![input, add])
}

pub(crate) async fn add<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Ok(req) = serde_json::from_value::<AddRepoPayload>(payload.clone()) else {
        return Ok(invalid_action("room_id is required"));
    };
    let room_id = req.room_id.trim();
    if room_id.is_empty() {
        return Ok(invalid_action("room_id is required"));
    }
    let mut state = load_state(host).await;
    let form = form_for(&state, room_id);
    let raw = req
        .fields
        .get(&repo_field(room_id, form))
        .map_or("", String::as_str);
    let repo = match repos::parse_repo(raw) {
        Ok(repo) => repo,
        Err(msg) => {
            save_error(host, &mut state, room_id, msg).await?;
            return Ok(invalid_action(msg));
        }
    };
    match repos::register(host, room_id, &repo, None).await {
        Ok(()) => {
            state.room_id = room_id.to_owned();
            state.form = form + 1;
            state.error.clear();
            store::put(host, STATE_KEY, &state).await?;
            Ok(UiActionRes {
                ok: true,
                message: None,
                data: json!({ "room_id": room_id, "repo": repo }),
            })
        }
        Err(err) => {
            save_error(host, &mut state, room_id, &err.message).await?;
            Ok(invalid_action(&err.message))
        }
    }
}

pub(crate) async fn set_pr_events<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Ok(req) = serde_json::from_value::<SetPrEventsPayload>(payload.clone()) else {
        return Ok(invalid_action("room_id, repo and checked are required"));
    };
    let room_id = req.room_id.trim();
    let repo = req.repo.trim();
    if room_id.is_empty() || repo.is_empty() {
        return Ok(invalid_action("room_id and repo are required"));
    }
    match repos::set_pr_events(host, room_id, repo, req.checked).await {
        Ok(()) => {
            clear_error(host).await?;
            Ok(UiActionRes {
                ok: true,
                message: None,
                data: json!({ "room_id": room_id, "repo": repo, "pr_events": req.checked }),
            })
        }
        Err(err) => {
            let mut state = load_state(host).await;
            save_error(host, &mut state, room_id, &err.message).await?;
            Ok(invalid_action(&err.message))
        }
    }
}

pub(crate) async fn remove<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Ok(req) = serde_json::from_value::<RemoveRepoPayload>(payload.clone()) else {
        return Ok(invalid_action("room_id and repo are required"));
    };
    let room_id = req.room_id.trim();
    let repo = req.repo.trim();
    if room_id.is_empty() || repo.is_empty() {
        return Ok(invalid_action("room_id and repo are required"));
    }
    match repos::unregister(host, room_id, repo).await {
        Ok(()) => {
            clear_error(host).await?;
            Ok(UiActionRes {
                ok: true,
                message: None,
                data: json!({ "room_id": room_id, "repo": repo }),
            })
        }
        Err(err) => {
            let mut state = load_state(host).await;
            save_error(host, &mut state, room_id, &err.message).await?;
            Ok(invalid_action(&err.message))
        }
    }
}

async fn save_error<H: Host + ?Sized>(
    host: &H,
    state: &mut RepoUiState,
    room_id: &str,
    message: &str,
) -> Result<(), HostError> {
    if state.room_id != room_id {
        state.room_id = room_id.to_owned();
        state.form = 0;
    }
    state.error = message.to_owned();
    store::put(host, STATE_KEY, state).await?;
    emit_selection_updated(host).await;
    Ok(())
}
