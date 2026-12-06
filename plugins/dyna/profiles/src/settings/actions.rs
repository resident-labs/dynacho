use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::Value;

use super::editor::RATINGS;
use super::{
    ACTION_CLOSE, ACTION_CODEMODE_ONLY, ACTION_DELETE, ACTION_DELETE_ASK, ACTION_DELETE_KEEP,
    ACTION_MODEL, ACTION_NEW, ACTION_OPEN, ACTION_PROVIDER, ACTION_SAVE, ACTION_SEARCH,
    ACTION_THINKING, Editor, EditorStatus, Field, Ui, UiState, field_id, outcome,
};
use crate::edit::apply_edit;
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
    provider: String,
}

#[derive(Deserialize)]
struct PickModel {
    generation: u64,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    value: Option<String>,
}

#[derive(Deserialize)]
struct PickThinking {
    generation: u64,
    #[serde(default)]
    thinking: Option<ReasoningEffort>,
}

#[derive(Deserialize)]
struct SetCodemodeOnly {
    generation: u64,
    checked: bool,
}

#[derive(Deserialize)]
struct Open {
    name: String,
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
            let providers = crate::route::list_account_providers(host)
                .await
                .unwrap_or_default();
            let default_provider = providers.first().map(|p| p.id.clone());
            let default_codemode =
                super::codemode_support(default_provider.as_deref(), &providers).is_some();
            state.open(None, default_provider, default_codemode);
            Ok(())
        }
        ACTION_OPEN => open(host, state, parse(payload)?).await,
        ACTION_CLOSE => {
            state.editor = None;
            Ok(())
        }
        ACTION_PROVIDER => pick_provider(host, state, parse(payload)?).await,
        ACTION_MODEL => pick_model(state, payload),
        ACTION_THINKING => {
            let pick: PickThinking = parse(payload)?;
            edit_current(state, pick.generation, |editor| {
                editor.thinking = pick.thinking
            })
        }
        ACTION_CODEMODE_ONLY => set_codemode_only(state, payload),
        ACTION_SAVE => save(host, state, &payload).await,
        ACTION_DELETE_ASK => {
            let at: Generation = parse(payload)?;
            edit_current(state, at.generation, |editor| {
                editor.status = EditorStatus::ConfirmingDelete;
            })
        }
        ACTION_DELETE_KEEP => {
            if let Some(editor) = state.editor.as_mut()
                && editor.status == EditorStatus::ConfirmingDelete
            {
                editor.status = EditorStatus::Editing;
            }
            Ok(())
        }
        ACTION_DELETE => delete(host, state, parse(payload)?).await,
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
            state.open(Some(&profile), None, false);
            Ok(())
        }
        Ok(None) => {
            state.editor = None;
            Err(format!("Profile {} no longer exists.", req.name))
        }
        Err(error) => Err(error.message),
    }
}

async fn pick_provider<H: Host + ?Sized>(
    host: &H,
    state: &mut UiState,
    pick: PickProvider,
) -> Result<(), String> {
    let default_codemode = match crate::route::list_account_providers(host).await {
        Ok(providers) => providers
            .iter()
            .find(|p| p.id == pick.provider)
            .map(crate::route::supports_codemode_only),
        Err(_) => None,
    };
    edit_current(state, pick.generation, |editor| {
        if editor.provider.as_deref() != Some(pick.provider.as_str()) {
            editor.model.clear();
        }
        editor.provider = Some(pick.provider);
        if editor.existing.is_none()
            && !editor.codemode_only_touched
            && let Some(supported) = default_codemode
        {
            editor.codemode_only = supported;
        }
    })
}

fn pick_model(state: &mut UiState, payload: Value) -> Result<(), String> {
    let pick: PickModel = parse(payload)?;
    let picked = pick
        .model
        .or(pick.value)
        .ok_or_else(|| "bad action payload: missing model or value".to_owned())?;
    let model = picked.trim().to_owned();
    edit_current(state, pick.generation, |editor| {
        editor.model = model;
        if matches!(editor.error, Some((Field::Model, _))) {
            editor.error = None;
        }
    })
}

fn set_codemode_only(state: &mut UiState, payload: Value) -> Result<(), String> {
    let toggle: SetCodemodeOnly = parse(payload)?;
    edit_current(state, toggle.generation, |editor| {
        editor.codemode_only = toggle.checked;
        editor.codemode_only_touched = true;
        if editor.status == EditorStatus::Saved {
            editor.status = EditorStatus::Editing;
        }
    })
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
    editor.status = EditorStatus::Editing;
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
    let touched = editor.codemode_only_touched;
    let saved = persist_editor(host, creating, touched, profile).await?;
    let name = match saved {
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
            state.open(Some(&profile), None, false);
        }
        state.notice = Some(format!("Created {name}."));
    } else {
        if let Ok(Some(stored)) = store::get_profile(host, &name).await {
            editor.codemode_only = stored.codemode_only;
        }
        editor.codemode_only_touched = false;
        editor.error = None;
        editor.status = EditorStatus::Saved;
    }
    Ok(())
}

async fn persist_editor<H: Host + ?Sized>(
    host: &H,
    creating: bool,
    touched: bool,
    profile: Profile,
) -> Result<Result<Value, crate::host::HostError>, String> {
    if creating {
        return Ok(apply_edit(host, Edit::Create { profile }).await);
    }
    let kept = store::get_profile(host, &profile.name)
        .await
        .map_err(|error| error.message)?;
    let merged = Profile {
        max_concurrent: kept.as_ref().and_then(|p| p.max_concurrent),
        context_budget: kept.as_ref().and_then(|p| p.context_budget),
        ..profile
    };
    if touched {
        Ok(apply_edit(host, Edit::Update { profile: merged }).await)
    } else {
        Ok(crate::edit::update_without_codemode(host, merged).await)
    }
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
    let provider = editor
        .provider
        .clone()
        .ok_or_else(|| (Field::Provider, "Choose a provider.".to_owned()))?;
    let model = editor.model.trim().to_owned();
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
    Ok(Profile {
        name,
        provider,
        model,
        thinking: editor.thinking,
        description: text(fields, "description", g),
        ratings: Ratings {
            taste: ratings[0],
            diagnostics: ratings[1],
            intelligence: ratings[2],
            cost: ratings[3],
        },
        max_concurrent: None,
        context_budget: None,
        codemode_only: editor.codemode_only,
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
    match apply_edit(host, Edit::Remove { name: name.clone() }).await {
        Ok(_) => {
            state.editor = None;
            state.notice = Some(format!("Deleted {name}."));
            Ok(())
        }
        Err(error) => {
            let message = format!("Not deleted: {}", error.message);
            editor.status = EditorStatus::Editing;
            editor.error = Some((Field::Form, message.clone()));
            Err(message)
        }
    }
}
