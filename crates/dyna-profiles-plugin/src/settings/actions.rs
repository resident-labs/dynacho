use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::Value;

use super::editor::RATINGS;
use super::{
    ACTION_CLOSE, ACTION_DELETE, ACTION_DELETE_ASK, ACTION_DELETE_KEEP, ACTION_HOST_DEFAULT,
    ACTION_NEW, ACTION_OPEN, ACTION_PROVIDER, ACTION_ROOM_DEFAULT, ACTION_SAVE, ACTION_SEARCH,
    ACTION_THINKING, Choice, Editor, Field, Ui, UiState, field_id, outcome,
};
use crate::edit::{apply_edit, set_host_default, set_room_default};
use crate::host::{Host, HostError};
use crate::models::{Edit, MAX_RATING, Profile, Ratings, valid_name};
use crate::store;

#[derive(Deserialize)]
struct Generation {
    generation: u64,
}

#[derive(Deserialize)]
struct PickProvider {
    generation: u64,
    #[serde(flatten)]
    choice: Choice,
}

#[derive(Deserialize)]
struct PickThinking {
    generation: u64,
    #[serde(default)]
    thinking: Option<ReasoningEffort>,
}

#[derive(Deserialize)]
struct Open {
    name: String,
}

#[derive(Deserialize)]
struct HostDefault {
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Deserialize)]
struct RoomDefault {
    room_id: String,
    #[serde(default)]
    profile: Option<String>,
}

pub(crate) async fn handle_action<H: Host + ?Sized>(
    host: &H,
    ui: &Ui,
    req: UiActionReq,
) -> UiActionRes {
    let mut state = ui.get();
    state.notice = None;
    let result = apply(host, &mut state, &req.action_id, req.payload).await;
    ui.set(state);
    outcome(result)
}

async fn apply<H: Host + ?Sized>(
    host: &H,
    state: &mut UiState,
    action_id: &str,
    payload: Value,
) -> Result<(), String> {
    match action_id {
        ACTION_SEARCH => {
            search(state, &payload);
            Ok(())
        }
        ACTION_NEW => {
            state.open(None);
            Ok(())
        }
        ACTION_OPEN => open(host, state, parse(payload)?).await,
        ACTION_CLOSE => {
            state.editor = None;
            Ok(())
        }
        ACTION_PROVIDER => {
            let pick: PickProvider = parse(payload)?;
            edit_current(state, pick.generation, |editor| {
                editor.choice = Some(pick.choice);
            })
        }
        ACTION_THINKING => {
            let pick: PickThinking = parse(payload)?;
            edit_current(state, pick.generation, |editor| {
                editor.thinking = pick.thinking
            })
        }
        ACTION_SAVE => save(host, state, &payload).await,
        ACTION_DELETE_ASK => {
            let at: Generation = parse(payload)?;
            edit_current(state, at.generation, |editor| editor.confirming = true)
        }
        ACTION_DELETE_KEEP => {
            if let Some(editor) = state.editor.as_mut() {
                editor.confirming = false;
            }
            Ok(())
        }
        ACTION_DELETE => delete(host, state, parse(payload)?).await,
        ACTION_ROOM_DEFAULT | ACTION_HOST_DEFAULT => {
            set_default(host, state, action_id, payload).await
        }
        other => Err(format!("dyna.profiles has no action {other}")),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(payload: Value) -> Result<T, String> {
    serde_json::from_value(payload).map_err(|error| format!("bad action payload: {error}"))
}

fn search(state: &mut UiState, payload: &Value) {
    let query = payload
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if query.is_empty() && !state.query.is_empty() {
        state.search_generation += 1;
    }
    state.query = query;
}

async fn open<H: Host + ?Sized>(host: &H, state: &mut UiState, req: Open) -> Result<(), String> {
    let already = state
        .editor
        .as_ref()
        .is_some_and(|editor| editor.existing.as_deref() == Some(req.name.as_str()));
    if already {
        state.editor = None;
        return Ok(());
    }
    match store::get_profile(host, &req.name).await {
        Ok(Some(profile)) => {
            state.open(Some(&profile));
            Ok(())
        }
        Ok(None) => {
            state.editor = None;
            Err(format!("Profile {} no longer exists.", req.name))
        }
        Err(error) => Err(error.message),
    }
}

fn edit_current(
    state: &mut UiState,
    generation: u64,
    change: impl FnOnce(&mut Editor),
) -> Result<(), String> {
    match state.editor.as_mut() {
        Some(editor) if editor.generation == generation => {
            change(editor);
            Ok(())
        }
        _ => Err("That form was closed.".to_owned()),
    }
}

async fn save<H: Host + ?Sized>(
    host: &H,
    state: &mut UiState,
    payload: &Value,
) -> Result<(), String> {
    let at: Generation = parse(payload.clone())?;
    let Some(editor) = state
        .editor
        .as_mut()
        .filter(|e| e.generation == at.generation)
    else {
        return Err("That form was closed.".to_owned());
    };
    editor.saved = false;
    let fields = payload.get("fields").cloned().unwrap_or(Value::Null);
    let profile = match read_form(editor, &fields) {
        Ok(profile) => profile,
        Err(error) => {
            let message = error.1.clone();
            editor.error = Some(error);
            return Err(message);
        }
    };
    let creating = editor.existing.is_none();
    let edit = if creating {
        Edit::Create { profile }
    } else {
        Edit::Update { profile }
    };
    let name = match apply_edit(host, "", edit).await {
        Ok(value) => saved_name(&value),
        Err(error) => {
            let error = refusal(&error);
            let message = error.1.clone();
            editor.error = Some(error);
            return Err(message);
        }
    };
    if creating {
        if let Ok(Some(profile)) = store::get_profile(host, &name).await {
            state.open(Some(&profile));
        }
        state.notice = Some(format!("Created {name}."));
    } else {
        editor.error = None;
        editor.saved = true;
    }
    Ok(())
}

fn saved_name(value: &Value) -> String {
    value
        .pointer("/profile/name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn text(fields: &Value, kind: &str, generation: u64) -> String {
    fields
        .get(field_id(kind, generation))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn read_form(editor: &Editor, fields: &Value) -> Result<Profile, (Field, String)> {
    let g = editor.generation;
    let name = match &editor.existing {
        Some(name) => name.clone(),
        None => new_name(&text(fields, "name", g))?,
    };
    let choice = editor
        .choice
        .clone()
        .ok_or_else(|| (Field::Provider, "Choose a provider.".to_owned()))?;
    let model = text(fields, "model", g);
    if model.is_empty() {
        return Err((Field::Model, "Enter the model's ID.".to_owned()));
    }
    let mut ratings = [0u8; 4];
    for (slot, (kind, label)) in ratings.iter_mut().zip(RATINGS) {
        *slot = rating(&text(fields, kind, g)).ok_or_else(|| {
            (
                Field::Ratings,
                format!("{label} is a whole number from 1 to {MAX_RATING}, or empty."),
            )
        })?;
    }
    let cap = text(fields, "cap", g);
    let max_concurrent = match cap.parse::<u32>() {
        _ if cap.is_empty() => None,
        Ok(0) => None,
        Ok(n) => Some(n),
        Err(_) => {
            return Err((
                Field::Cap,
                "A whole number, or empty for no limit.".to_owned(),
            ));
        }
    };
    Ok(Profile {
        name,
        provider: choice.provider,
        route: choice.route,
        model,
        thinking: editor.thinking,
        description: text(fields, "description", g),
        ratings: Ratings {
            taste: ratings[0],
            diagnostics: ratings[1],
            intelligence: ratings[2],
            cost: ratings[3],
        },
        max_concurrent,
    })
}

fn new_name(raw: &str) -> Result<String, (Field, String)> {
    if raw.is_empty() {
        return Err((Field::Name, "Enter a name.".to_owned()));
    }
    valid_name(raw).map_err(|error| (Field::Name, sentence(&error.message)))
}

fn rating(raw: &str) -> Option<u8> {
    if raw.is_empty() {
        return Some(0);
    }
    raw.parse::<u8>()
        .ok()
        .filter(|n| (1..=MAX_RATING).contains(n))
}

fn refusal(error: &HostError) -> (Field, String) {
    match error.code.as_str() {
        "profile_exists" => (
            Field::Name,
            "A profile with this name already exists.".to_owned(),
        ),
        "profile_not_found" => (
            Field::Form,
            "This profile was deleted meanwhile.".to_owned(),
        ),
        "invalid_profile" => (Field::Form, sentence(&error.message)),
        _ => (
            Field::Form,
            format!("The profile wasn't saved: {}", sentence(&error.message)),
        ),
    }
}

fn sentence(message: &str) -> String {
    let mut chars = message.trim().chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return "No reason given.".to_owned(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

async fn delete<H: Host + ?Sized>(
    host: &H,
    state: &mut UiState,
    at: Generation,
) -> Result<(), String> {
    let Some(editor) = state
        .editor
        .as_mut()
        .filter(|e| e.generation == at.generation)
    else {
        return Err("That form was closed.".to_owned());
    };
    let Some(name) = editor.existing.clone() else {
        return Err("A new profile has nothing to delete.".to_owned());
    };
    match apply_edit(host, "", Edit::Remove { name: name.clone() }).await {
        Ok(_) => {
            state.editor = None;
            state.notice = Some(format!("Deleted {name}."));
            Ok(())
        }
        Err(error) => {
            let message = format!("{name} wasn't deleted: {}", sentence(&error.message));
            editor.confirming = false;
            editor.error = Some((Field::Form, message.clone()));
            Err(message)
        }
    }
}

async fn set_default<H: Host + ?Sized>(
    host: &H,
    state: &mut UiState,
    action_id: &str,
    payload: Value,
) -> Result<(), String> {
    let result = if action_id == ACTION_HOST_DEFAULT {
        let req: HostDefault = parse(payload)?;
        set_host_default(host, req.profile.as_deref())
            .await
            .map(|_| ())
    } else {
        let req: RoomDefault = parse(payload)?;
        set_room_default(host, &req.room_id, req.profile.as_deref())
            .await
            .map(|_| ())
    };
    match result {
        Ok(()) => {
            state.room_error = None;
            Ok(())
        }
        Err(error) => {
            let message = format!("The default didn't change: {}", sentence(&error.message));
            state.room_error = Some(message.clone());
            Err(message)
        }
    }
}
