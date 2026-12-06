use dyna_ui_nodes::{
    self as nodes, Action, field_group, group, group_heading, icon_tile, section_title,
};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiActionRes,
    UiNode, UiSurface, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ToggleRowSpec, room_repos, toggle_setting_row};
use crate::api::{emit_selection_updated, invalid_action, required_str};
use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, ROOMS_SERVICE, ROOMS_UI_SERVICE, SERVICE, UI_SHELL};
use crate::repos::{self, RoomRepo};
use crate::rooms::RoomView;
use crate::store;

pub(crate) const SLOT_ROOM_SETTINGS: &str = "room_settings";
pub(crate) const ACTION_OPEN_ROOM: &str = "ui.open_room_settings";
pub(crate) const ACTION_RENAME: &str = "ui.rename_room";
pub(crate) const ACTION_APPROVAL: &str = "ui.set_room_approval";
pub(crate) const ACTION_RUNTIME: &str = "ui.set_room_runtime";

#[derive(Deserialize)]
struct ShellExtRes {
    #[serde(default)]
    slot_providers: Vec<SlotProviderEntry>,
}

#[derive(Deserialize)]
struct SlotProviderEntry {
    id: String,
    service: String,
    slot: String,
    #[serde(default)]
    priority: i32,
}

async fn room_settings_sections<H: Host + ?Sized>(host: &H, room_id: &str) -> Vec<UiNode> {
    let Ok(ext) =
        call_json::<_, _, ShellExtRes>(host, UI_SHELL, "list_extensions", &Value::Null).await
    else {
        return Vec::new();
    };
    let mut providers: Vec<SlotProviderEntry> = ext
        .slot_providers
        .into_iter()
        .filter(|p| p.slot == SLOT_ROOM_SETTINGS)
        .collect();
    providers.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
    let req = json!({
        "slot": SLOT_ROOM_SETTINGS,
        "room_id": room_id,
    });
    let mut sections = Vec::new();
    for provider in providers {
        if let Ok(surface) =
            call_json::<_, _, UiSurface>(host, &provider.service, "render_ui", &req).await
        {
            sections.push(surface.root);
        }
    }
    sections
}

#[derive(Deserialize)]
struct RoomDetail {
    #[serde(default)]
    approval_required: bool,
    #[serde(default)]
    runtime: Option<String>,
}

fn name_field(room_id: &str) -> String {
    format!("dyna.ui.settings.room-name.{room_id}")
}

pub(super) async fn section<H: Host + ?Sized>(
    host: &H,
    rooms: Result<&[RoomView], &HostError>,
) -> UiNode {
    let mut children = vec![section_title(
        "Rooms",
        "Rename a room, manage its repositories and machines, choose whether its sessions need approval, or pause it.",
    )];
    match rooms {
        Ok([]) => children.push(nodes::text("No rooms yet.", TextSize::Xs, UiTone::Muted)),
        Ok(rooms) => children.push(room_group(host, rooms).await),
        Err(err) => children.push(nodes::text(
            format!("Couldn't load rooms: {}", err.message),
            TextSize::Xs,
            UiTone::Danger,
        )),
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(18),
            ..NodeStyle::default()
        },
        children,
    )
}

async fn room_group<H: Host + ?Sized>(host: &H, rooms: &[RoomView]) -> UiNode {
    let open = store::settings_room(host).await.unwrap_or_default();
    let runtimes = if open.is_empty() {
        None
    } else {
        Some(super::runtimes::list(host).await)
    };
    let mut rows = Vec::new();
    for room in rooms {
        let panel = if room.id == open {
            let room_info = room_detail(host, &room.id).await;
            let room_repos_res = repos::list(host, &room.id).await;
            let repo_ui = room_repos::load_state(host).await;
            let extra_sections = room_settings_sections(host, &room.id).await;
            Some(detail(
                room,
                &RoomPanelData {
                    detail: room_info,
                    runtimes: runtimes.as_ref(),
                    repos: room_repos_res.as_deref(),
                    repo_ui: &repo_ui,
                    extra_sections,
                },
            ))
        } else {
            None
        };
        rows.push(room_row(room, panel));
    }
    group(group_heading(&format!("ROOMS · {}", rooms.len())), rows)
}

async fn room_detail<H: Host + ?Sized>(host: &H, room_id: &str) -> Result<RoomDetail, HostError> {
    let req = json!({ "room_id": room_id });
    call_json(host, ROOMS_SERVICE, "get_room", &req).await
}

fn room_row(room: &RoomView, panel: Option<UiNode>) -> UiNode {
    let mut right = Vec::new();
    if room.paused {
        right.push(nodes::text("Paused", TextSize::Xs, UiTone::Muted));
    }
    let chevron = if panel.is_some() {
        "chevron-down"
    } else {
        "chevron-right"
    };
    right.push(nodes::icon(chevron, 14, UiTone::Muted));
    let header = UiNode::Clickable {
        id: format!("dyna.ui.settings.room.{}", room.id),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_OPEN_ROOM.to_owned(),
        payload: json!({ "room_id": room.id }),
        children: vec![
            nodes::row(
                12,
                vec![
                    icon_tile("users", room.paused),
                    nodes::bold(room.name.as_str(), TextSize::Sm, UiTone::Default),
                ],
            ),
            nodes::row(8, right),
        ],
        context_menu: Vec::new(),
    };
    let mut blocks = vec![header];
    blocks.extend(panel);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            ..NodeStyle::default()
        },
        blocks,
    )
}

struct RoomPanelData<'a> {
    detail: Result<RoomDetail, HostError>,
    runtimes: Option<&'a nacho_contracts::runtime::ListRuntimesRes>,
    repos: Result<&'a [RoomRepo], &'a HostError>,
    repo_ui: &'a room_repos::RepoUiState,
    extra_sections: Vec<UiNode>,
}

fn detail(room: &RoomView, data: &RoomPanelData<'_>) -> UiNode {
    let mut children = vec![name_row(room)];
    match &data.detail {
        Ok(detail) => {
            if let Some(runtimes) = data.runtimes {
                children.push(field_group(
                    "Runtime",
                    Some("Default for new sessions"),
                    super::runtimes::picker_dropdown(
                        &format!("dyna.ui.settings.room-runtime.{}", room.id),
                        detail.runtime.as_deref(),
                        runtimes,
                        ACTION_RUNTIME,
                        json!({ "room_id": room.id }),
                    ),
                    None,
                ));
            }
            children.push(toggle_setting_row(ToggleRowSpec {
                id: "dyna.ui.settings.room-approval",
                title: "Requires approval",
                subtitle: "Starting, moving or closing a session waits for approval.",
                checked: detail.approval_required,
                service: SERVICE,
                action_id: ACTION_APPROVAL,
                payload: json!({ "room_id": room.id }),
            }));
        }
        Err(err) => children.push(nodes::text(
            format!("Couldn't load this room's settings: {}", err.message),
            TextSize::Xs,
            UiTone::Danger,
        )),
    }
    children.push(room_repos::section(&room.id, data.repos, data.repo_ui));
    children.extend(data.extra_sections.iter().cloned());
    children.push(pause_row(room));
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(16),
            padding_x: Some(16),
            padding_y: Some(16),
            bg: Some(SurfaceBg::Code),
            border: Some(BorderSide::Top),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        children,
    )
}

fn name_row(room: &RoomView) -> UiNode {
    let field = name_field(&room.id);
    let input = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: field.clone(),
            placeholder: "Room name".to_owned(),
            value: room.name.clone(),
            icon: None,
            shortcut_hint: None,
            masked: false,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: Some(ACTION_RENAME.to_owned()),
        }],
    );
    let save = Action::new(ID, "dyna.ui.settings.room-rename", SERVICE, ACTION_RENAME)
        .label("Rename")
        .variant(ButtonVariant::Secondary)
        .payload(json!({}))
        .fields([&field])
        .build();
    field_group("Name", None, nodes::row(8, vec![input, save]), None)
}

fn pause_row(room: &RoomView) -> UiNode {
    let (title, subtitle, label) = if room.paused {
        (
            "Paused",
            "Its sessions don't wake, and it stays off the rail and Home until you resume it.",
            "Resume room",
        )
    } else {
        (
            "Active",
            "Pausing stops its sessions from waking and takes it off the rail and Home.",
            "Pause room",
        )
    };
    let copy = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold(title, TextSize::Sm, UiTone::Default),
            nodes::text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    );
    let button = Action::new(
        ID,
        "dyna.ui.settings.room-pause",
        ROOMS_UI_SERVICE,
        "rooms.set_paused",
    )
    .label(label)
    .variant(ButtonVariant::Secondary)
    .payload(json!({ "room_id": room.id, "paused": !room.paused }))
    .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            ..NodeStyle::default()
        },
        vec![copy, button],
    )
}

pub(crate) async fn open<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(room_id) = required_str(payload, "room_id") else {
        return Ok(invalid_action("room_id is required"));
    };
    let open = if store::settings_room(host).await? == room_id {
        String::new()
    } else {
        room_id
    };
    store::set_settings_room(host, &open).await?;
    room_repos::clear_error(host).await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: json!({ "room_id": open }),
    })
}

pub(crate) async fn rename<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let room_id = store::settings_room(host).await?;
    if room_id.is_empty() {
        return Ok(invalid_action("no room is open"));
    }
    let typed = payload["fields"][name_field(&room_id)]
        .as_str()
        .or_else(|| payload["text"].as_str())
        .unwrap_or_default();
    update(host, json!({ "room_id": room_id, "name": typed })).await
}

pub(crate) async fn set_approval<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(room_id) = required_str(payload, "room_id") else {
        return Ok(invalid_action("room_id is required"));
    };
    let Some(checked) = payload["checked"].as_bool() else {
        return Ok(invalid_action("checked is required"));
    };
    update(
        host,
        json!({ "room_id": room_id, "approval_required": checked }),
    )
    .await
}

pub(crate) async fn set_runtime<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(room_id) = required_str(payload, "room_id") else {
        return Ok(invalid_action("room_id is required"));
    };
    let runtime = payload["runtime"]
        .as_str()
        .map(str::trim)
        .filter(|rt| !rt.is_empty());
    let req = json!({ "room_id": room_id, "runtime": runtime });
    Ok(
        match call_json::<_, _, Value>(host, ROOMS_SERVICE, "set_room_runtime", &req).await {
            Ok(room) => UiActionRes {
                ok: true,
                message: None,
                data: room,
            },
            Err(err) => invalid_action(&err.message),
        },
    )
}

async fn update<H: Host + ?Sized>(host: &H, req: Value) -> Result<UiActionRes, HostError> {
    Ok(
        match call_json::<_, _, Value>(host, ROOMS_SERVICE, "update_room", &req).await {
            Ok(room) => UiActionRes {
                ok: true,
                message: None,
                data: room,
            },
            Err(err) => invalid_action(&err.message),
        },
    )
}
