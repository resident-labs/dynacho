use std::collections::BTreeMap;

use dyna_ui_nodes::{self as nodes, Action, Dropdown, MenuItem, field_group, section_title};
use nacho_contracts::services;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, KeybindingScope, NodeStyle,
    RegisterKeybindingsReq, SurfaceBg, TextSize, UiActionRes, UiActionTarget, UiKeybinding, UiNode,
    UiTone,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{emit_selection_updated, handle_select_room, invalid_action, required_str};
use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, ROOMS_SERVICE, SERVICE};
use crate::repos;
use crate::rooms::{self, RoomView};
use crate::store;

pub(crate) const ACTION_OPEN: &str = "new_room.open";
const ACTION_CANCEL: &str = "new_room.cancel";
const ACTION_CREATE: &str = "new_room.create";
const ACTION_RETRY_REPO: &str = "new_room.retry_repo";
const ACTION_OPEN_CREATED: &str = "new_room.open_created";
const ACTION_PROFILE: &str = "new_room.profile";
const ACTION_RUNTIME: &str = "new_room.runtime";

const REPO_HELPER: &str =
    "Sessions in the room clone it. If adding it fails, the room still exists.";

const PROFILES_SERVICE: &str = "service.dyna_profiles";
const STATE_KEY: &str = "new_room";
const FORM_KEY: &str = "new_room_form";
const RESERVED: [&str; 4] = ["root", "parent", "children", "siblings"];
const PATTERN_PROBLEM: &str =
    "Use 1 to 64 letters, digits, dots, underscores or hyphens, starting with a letter or digit.";

#[derive(Default, Serialize, Deserialize)]
struct NewRoomState {
    form: u32,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    runtime: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    created_room_id: Option<String>,
    #[serde(default)]
    problem: String,
    #[serde(default)]
    repo_problem: String,
    #[serde(default)]
    error: String,
}

#[derive(Default, Deserialize)]
struct CreatePayload {
    #[serde(default)]
    form: Option<u32>,
    #[serde(default)]
    fields: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct RetryRepoPayload {
    form: u32,
    room_id: String,
    #[serde(default)]
    fields: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct OpenCreatedPayload {
    form: u32,
    room_id: String,
}

#[derive(Deserialize)]
struct ProfileView {
    name: String,
    #[serde(default)]
    model: String,
}

#[derive(Deserialize)]
struct ProfilesRes {
    #[serde(default)]
    profiles: Vec<ProfileView>,
}

#[derive(Deserialize)]
struct CreatedRoom {
    id: String,
}

#[derive(Deserialize)]
struct CreateRoomRes {
    room: CreatedRoom,
}

pub(crate) fn name_problem(name: &str, rooms: &[RoomView]) -> Option<&'static str> {
    let mut chars = name.chars();
    let lead = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !lead || !rest || name.len() > 64 {
        return Some(PATTERN_PROBLEM);
    }
    if RESERVED.contains(&name) {
        return Some("This name is reserved.");
    }
    if rooms.iter().any(|room| room.name == name) {
        return Some("This name is already in use.");
    }
    None
}

fn name_field(form: u32) -> String {
    format!("dyna.ui.new-room.name.{form}")
}

fn repo_field(form: u32) -> String {
    format!("dyna.ui.new-room.repo.{form}")
}

async fn load<H: Host + ?Sized>(host: &H) -> Result<Option<NewRoomState>, HostError> {
    Ok(store::get::<_, Option<NewRoomState>>(host, STATE_KEY)
        .await?
        .flatten())
}

pub(crate) async fn modal<H: Host + ?Sized>(
    host: &H,
    rooms: &[RoomView],
    active_view: &str,
) -> Result<Option<UiNode>, HostError> {
    let first = rooms.is_empty();
    if first && active_view == crate::shell::VIEW_SETTINGS {
        return Ok(None);
    }
    let Some(state) = load(host)
        .await?
        .or_else(|| first.then(NewRoomState::default))
    else {
        return Ok(None);
    };
    let profiles = call_json::<_, _, ProfilesRes>(host, PROFILES_SERVICE, "list", &json!({}))
        .await
        .map(|res| res.profiles);
    let runtimes = crate::settings::runtimes::list(host).await;
    Ok(Some(overlay(&state, profiles, &runtimes, first)))
}

fn overlay(
    state: &NewRoomState,
    profiles: Result<Vec<ProfileView>, HostError>,
    runtimes: &nacho_contracts::runtime::ListRuntimesRes,
    first: bool,
) -> UiNode {
    let dismissible = !first || state.created_room_id.is_some();
    let content = match state.created_room_id.as_deref() {
        Some(room_id) => repo_retry_body(state, room_id),
        None => form_body(state, profiles, runtimes, first),
    };
    let card = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            width: Some(440),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::All),
            radius: Some(12),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        vec![header(!dismissible), content],
    );
    UiNode::Overlay {
        id: "dyna.ui.new-room".to_owned(),
        dim_backdrop: true,
        dismiss: dismissible.then(|| UiActionTarget {
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: ACTION_CANCEL.to_owned(),
            payload: Value::Null,
        }),
        children: vec![card],
    }
}

fn header(first: bool) -> UiNode {
    let mut children = vec![nodes::bold("New room", TextSize::Sm, UiTone::Default)];
    if !first {
        children.push(
            Action::new(ID, "dyna.ui.new-room.close", SERVICE, ACTION_CANCEL)
                .icon("x")
                .tooltip("Close")
                .variant(ButtonVariant::Icon)
                .build(),
        );
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(44),
            padding_x: Some(16),
            border: Some(BorderSide::Bottom),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            ..NodeStyle::default()
        },
        children,
    )
}

fn body(children: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(16),
            padding_x: Some(16),
            padding_y: Some(16),
            ..NodeStyle::default()
        },
        children,
    )
}

fn input(field_id: String, placeholder: &str, value: &str) -> UiNode {
    UiNode::TextInput {
        field_id,
        placeholder: placeholder.to_owned(),
        value: value.to_owned(),
        icon: None,
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: None,
    }
}

fn hint(state: &NewRoomState) -> UiNode {
    if !state.problem.is_empty() {
        return nodes::text(state.problem.as_str(), TextSize::Xs, UiTone::Danger);
    }
    if state.name.is_empty() {
        return nodes::text(
            "Use letters, digits, dots, underscores or hyphens.",
            TextSize::Xs,
            UiTone::Muted,
        );
    }
    nodes::text(
        format!("Agents address it as #{}.", state.name),
        TextSize::Xs,
        UiTone::Muted,
    )
}

fn form_body(
    state: &NewRoomState,
    profiles: Result<Vec<ProfileView>, HostError>,
    runtimes: &nacho_contracts::runtime::ListRuntimesRes,
    first: bool,
) -> UiNode {
    let chosen = profiles
        .as_ref()
        .is_ok_and(|list| list.iter().any(|p| p.name == state.profile));
    let name = nodes::column(
        6,
        vec![
            field_group(
                "Name",
                None,
                input(name_field(state.form), "name", &state.name),
                None,
            ),
            hint(state),
        ],
    );
    let title = if first {
        "Create your first room"
    } else {
        "Create a room"
    };
    let intro =
        "Each room is one feed with its own root session. Root starts as soon as the room exists.";
    let profile = field_group("Root profile", None, picker(state, profiles, first), None);
    let runtime = runtime_field(state, runtimes);
    let repository = repo_form_field(state);
    let mut children = vec![
        section_title(title, intro),
        name,
        profile,
        runtime,
        repository,
    ];
    if !state.error.is_empty() {
        children.push(nodes::text(
            state.error.as_str(),
            TextSize::Xs,
            UiTone::Danger,
        ));
    }
    let mut buttons = Vec::new();
    if !first {
        buttons.push(
            Action::new(ID, "dyna.ui.new-room.cancel", SERVICE, ACTION_CANCEL)
                .label("Cancel")
                .variant(ButtonVariant::Secondary)
                .build(),
        );
    }
    buttons.push(
        Action::new(ID, "dyna.ui.new-room.create", SERVICE, ACTION_CREATE)
            .label("Create room")
            .variant(ButtonVariant::Primary)
            .payload(json!({ "form": state.form }))
            .fields([name_field(state.form), repo_field(state.form)])
            .disabled(!chosen)
            .build(),
    );
    children.push(nodes::justify_row(8, Justify::End, buttons));
    body(children)
}

fn repo_form_field(state: &NewRoomState) -> UiNode {
    let field = field_group(
        "Repository",
        Some("Optional"),
        input(repo_field(state.form), "owner/name", &state.repo),
        (!state.repo_problem.is_empty()).then_some(state.repo_problem.as_str()),
    );
    if !state.repo_problem.is_empty() {
        return field;
    }
    nodes::column(
        6,
        vec![field, nodes::text(REPO_HELPER, TextSize::Xs, UiTone::Muted)],
    )
}

fn repo_retry_body(state: &NewRoomState, room_id: &str) -> UiNode {
    let intro = format!(
        "Room #{} is ready, but its repository wasn't linked yet. Edit the repository and retry, or open the room now.",
        state.name
    );
    let repository = field_group(
        "Repository",
        None,
        input(repo_field(state.form), "owner/name", &state.repo),
        (!state.repo_problem.is_empty()).then_some(state.repo_problem.as_str()),
    );
    let target = json!({ "form": state.form, "room_id": room_id });
    let buttons = vec![
        Action::new(
            ID,
            "dyna.ui.new-room.open-created",
            SERVICE,
            ACTION_OPEN_CREATED,
        )
        .label("Open room")
        .variant(ButtonVariant::Secondary)
        .payload(target.clone())
        .build(),
        Action::new(
            ID,
            "dyna.ui.new-room.retry-repo",
            SERVICE,
            ACTION_RETRY_REPO,
        )
        .label("Retry repository")
        .variant(ButtonVariant::Primary)
        .payload(target)
        .fields([repo_field(state.form)])
        .build(),
    ];
    body(vec![
        section_title("Room created", &intro),
        repository,
        nodes::justify_row(8, Justify::End, buttons),
    ])
}

fn runtime_field(
    state: &NewRoomState,
    runtimes: &nacho_contracts::runtime::ListRuntimesRes,
) -> UiNode {
    let dropdown = crate::settings::runtimes::picker_dropdown(
        "dyna.ui.new-room.runtime",
        state.runtime.as_deref(),
        runtimes,
        ACTION_RUNTIME,
        json!({}),
    );
    field_group("Runtime", None, dropdown, None)
}

fn empty_profiles_notice(first: bool) -> UiNode {
    let copy = nodes::text(
        "Add a profile in Settings > Profiles before continuing.",
        TextSize::Xs,
        UiTone::Muted,
    );
    if !first {
        return copy;
    }
    let open_profiles = Action::new(
        ID,
        "dyna.ui.new-room.open-profiles",
        SERVICE,
        crate::settings::ACTION_SET_TAB,
    )
    .label("Open Profiles")
    .variant(ButtonVariant::Secondary)
    .payload(json!({ "tab": "profiles" }))
    .build();
    nodes::column(8, vec![copy, nodes::row(0, vec![open_profiles])])
}

fn picker(
    state: &NewRoomState,
    profiles: Result<Vec<ProfileView>, HostError>,
    first: bool,
) -> UiNode {
    let profiles = match profiles {
        Ok(list) if !list.is_empty() => list,
        Ok(_) => return empty_profiles_notice(first),
        Err(err) => {
            return nodes::text(
                format!("Couldn't load profiles: {}", err.message),
                TextSize::Xs,
                UiTone::Danger,
            );
        }
    };
    let mut label = "Choose a profile";
    let mut items = Vec::new();
    for profile in &profiles {
        let active = profile.name == state.profile;
        if active {
            label = profile.name.as_str();
        }
        let mut item = MenuItem::new(
            format!("dyna.ui.new-room.profile.{}", profile.name),
            profile.name.as_str(),
            ID,
            SERVICE,
            ACTION_PROFILE,
        )
        .payload(json!({ "profile": profile.name }))
        .build();
        item.subtitle = (!profile.model.is_empty()).then(|| profile.model.clone());
        item.active = active;
        items.push(item);
    }
    Dropdown::new("dyna.ui.new-room.profile", label)
        .items(items)
        .build()
}

pub(crate) async fn handle<H: Host + ?Sized>(
    host: &H,
    action_id: &str,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    match action_id {
        ACTION_OPEN => open(host).await,
        ACTION_CANCEL => close(host).await,
        ACTION_OPEN_CREATED => open_created(host, payload).await,
        ACTION_PROFILE => set_profile(host, payload).await,
        ACTION_RUNTIME => set_runtime(host, payload).await,
        ACTION_CREATE => create(host, payload).await,
        ACTION_RETRY_REPO => retry_repo(host, payload).await,
        _ => Ok(invalid_action(&format!("unknown action '{action_id}'"))),
    }
}

async fn open<H: Host + ?Sized>(host: &H) -> Result<UiActionRes, HostError> {
    if rooms::list_rooms(host).await?.is_empty() {
        crate::api::select_home(host).await?;
        return Ok(done());
    }
    let form = store::get::<_, u32>(host, FORM_KEY)
        .await?
        .unwrap_or_default()
        + 1;
    store::put(host, FORM_KEY, &form).await?;
    let state = NewRoomState {
        form,
        ..NewRoomState::default()
    };
    save(host, &state).await
}

async fn set_profile<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(profile) = required_str(payload, "profile") else {
        return Ok(invalid_action("profile is required"));
    };
    let mut state = load(host).await?.unwrap_or_default();
    state.profile = profile;
    save(host, &state).await
}

async fn set_runtime<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let mut state = load(host).await?.unwrap_or_default();
    state.runtime = payload["runtime"]
        .as_str()
        .map(str::trim)
        .filter(|rt| !rt.is_empty())
        .map(str::to_owned);
    save(host, &state).await
}

fn decode_create(payload: &Value) -> Result<CreatePayload, UiActionRes> {
    if payload.is_null() {
        return Ok(CreatePayload::default());
    }
    serde_json::from_value(payload.clone()).map_err(|_| invalid_action("invalid form payload"))
}

async fn create<H: Host + ?Sized>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let req = match decode_create(payload) {
        Ok(req) => req,
        Err(res) => return Ok(res),
    };
    let rooms = rooms::list_rooms(host).await?;
    let mut state = match load(host).await? {
        Some(state) if state.created_room_id.is_some() => return Ok(done()),
        Some(state) if req.form.is_some_and(|form| form != state.form) => return Ok(done()),
        Some(state) => state,
        None if !rooms.is_empty() || req.form.is_some_and(|form| form != 0) => return Ok(done()),
        None => NewRoomState::default(),
    };
    state.name = req
        .fields
        .get(&name_field(state.form))
        .map_or("", String::as_str)
        .trim()
        .to_owned();
    state.repo = req
        .fields
        .get(&repo_field(state.form))
        .map_or("", String::as_str)
        .trim()
        .to_owned();
    state.error.clear();
    state.repo_problem.clear();
    state.problem = name_problem(&state.name, &rooms)
        .unwrap_or_default()
        .to_owned();
    if !state.repo.is_empty()
        && let Err(msg) = repos::parse_repo(&state.repo)
    {
        state.repo_problem = msg.to_owned();
    }
    if !state.problem.is_empty() || !state.repo_problem.is_empty() {
        return save(host, &state).await;
    }
    let mut create_req = json!({ "name": state.name, "root_profile": state.profile });
    if let Some(runtime) = state.runtime.as_deref() {
        create_req["runtime"] = json!(runtime);
    }
    match call_json::<_, _, CreateRoomRes>(host, ROOMS_SERVICE, "create_room", &create_req).await {
        Ok(res) if state.repo.is_empty() => {
            clear(host).await?;
            handle_select_room(host, &json!({ "room_id": res.room.id })).await
        }
        Ok(res) => {
            state.created_room_id = Some(res.room.id.clone());
            register_and_open(host, &mut state, &res.room.id).await
        }
        Err(err) => {
            state.error = err.message;
            save(host, &state).await
        }
    }
}

async fn retry_repo<H: Host + ?Sized>(host: &H, payload: &Value) -> Result<UiActionRes, HostError> {
    let Ok(req) = serde_json::from_value::<RetryRepoPayload>(payload.clone()) else {
        return Ok(invalid_action("form and room_id are required"));
    };
    let Some(mut state) = load(host).await? else {
        return Ok(done());
    };
    if state.form != req.form || state.created_room_id.as_deref() != Some(req.room_id.as_str()) {
        return Ok(done());
    }
    state.repo = req
        .fields
        .get(&repo_field(state.form))
        .map_or("", String::as_str)
        .trim()
        .to_owned();
    state.error.clear();
    state.repo_problem.clear();
    if state.repo.is_empty() {
        state.repo_problem =
            "Enter owner/name to retry, or open the room without a repository.".to_owned();
        return save(host, &state).await;
    }
    if let Err(msg) = repos::parse_repo(&state.repo) {
        state.repo_problem = msg.to_owned();
        return save(host, &state).await;
    }
    register_and_open(host, &mut state, &req.room_id).await
}

async fn register_and_open<H: Host + ?Sized>(
    host: &H,
    state: &mut NewRoomState,
    room_id: &str,
) -> Result<UiActionRes, HostError> {
    match repos::register(host, room_id, &state.repo, None).await {
        Ok(()) => {
            clear(host).await?;
            handle_select_room(host, &json!({ "room_id": room_id })).await
        }
        Err(err) => {
            state.error.clear();
            state.repo_problem = err.message;
            save(host, state).await
        }
    }
}

async fn open_created<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Ok(req) = serde_json::from_value::<OpenCreatedPayload>(payload.clone()) else {
        return Ok(invalid_action("form and room_id are required"));
    };
    let Some(state) = load(host).await? else {
        return Ok(done());
    };
    if state.form != req.form || state.created_room_id.as_deref() != Some(req.room_id.as_str()) {
        return Ok(done());
    }
    clear(host).await?;
    handle_select_room(host, &json!({ "room_id": req.room_id })).await
}

async fn save<H: Host + ?Sized>(host: &H, state: &NewRoomState) -> Result<UiActionRes, HostError> {
    store::put(host, STATE_KEY, state).await?;
    bind_escape(host, true).await;
    emit_selection_updated(host).await;
    Ok(done())
}

async fn close<H: Host + ?Sized>(host: &H) -> Result<UiActionRes, HostError> {
    clear(host).await?;
    emit_selection_updated(host).await;
    Ok(done())
}

async fn clear<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    store::put(host, STATE_KEY, &Value::Null).await?;
    bind_escape(host, false).await;
    Ok(())
}

fn done() -> UiActionRes {
    UiActionRes {
        ok: true,
        message: None,
        data: Value::Null,
    }
}

async fn bind_escape<H: Host + ?Sized>(host: &H, bound: bool) {
    let mut bindings = Vec::new();
    if bound {
        bindings.push(UiKeybinding {
            id: "dyna.ui.new-room.escape".to_owned(),
            plugin_id: ID.to_owned(),
            chord: "escape".to_owned(),
            scope: KeybindingScope::Global,
            service: SERVICE.to_owned(),
            action_id: ACTION_CANCEL.to_owned(),
            payload: Value::Null,
            priority: 2,
        });
    }
    let req = RegisterKeybindingsReq {
        plugin_id: ID.to_owned(),
        bindings,
    };
    let _ = call_json::<_, _, Value>(host, services::UI, "register_keybindings", &req).await;
}
