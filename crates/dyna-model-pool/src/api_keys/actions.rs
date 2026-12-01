use nacho_contracts::providers::{
    ProviderStateRes, SaveProviderReq, TestProviderReq, TestProviderRes,
};
use nacho_contracts::ui::{UiActionReq, UiTone};
use nacho_kernel::{Context, Payload};
use serde_json::{Value, json};

use super::page::{key_field, url_field};
use super::view::{self, ready};
use super::{
    ACTION_CLOSE, ACTION_OPEN, ACTION_SAVE, ACTION_SELECT, ACTION_TEST, ApiKeysView, Notice,
};
use crate::DynaModelPoolPlugin;
use crate::signin::outcome;

const DETAIL_LIMIT: usize = 160;

impl DynaModelPoolPlugin {
    pub(crate) async fn handle_api_keys_action(&self, req: UiActionReq) -> Payload {
        let result = match req.action_id.as_str() {
            ACTION_OPEN => {
                self.update_api_keys(|ui| {
                    *ui = ApiKeysView {
                        open: true,
                        ..ApiKeysView::default()
                    }
                });
                Ok(())
            }
            ACTION_CLOSE => {
                self.update_api_keys(|ui| *ui = ApiKeysView::default());
                Ok(())
            }
            ACTION_SELECT => self.select_provider(&req.payload),
            ACTION_SAVE => self.save_provider(&req.payload).await,
            ACTION_TEST => self.test_provider(&req.payload).await,
            _ => self.clear_provider_key(&req.payload).await,
        };
        self.usage.notify_ui().await;
        match result {
            Ok(()) => outcome(true, None),
            Err(message) => outcome(false, Some(message)),
        }
    }

    fn select_provider(&self, payload: &Value) -> Result<(), String> {
        let provider_id = string(payload, "provider_id").ok_or("missing provider_id")?;
        self.update_api_keys(|ui| {
            ui.notice = None;
            ui.selected = if ui.selected.as_deref() == Some(provider_id.as_str()) {
                None
            } else {
                Some(provider_id)
            };
        });
        Ok(())
    }

    fn report(&self, provider_id: &str, result: &Result<String, String>) {
        let (message, tone) = match result {
            Ok(message) => (message.clone(), UiTone::Success),
            Err(message) => (message.clone(), UiTone::Danger),
        };
        self.update_api_keys(|ui| {
            ui.selected = Some(provider_id.to_owned());
            ui.notice = Some(Notice {
                provider_id: provider_id.to_owned(),
                message,
                tone,
            });
        });
    }

    async fn save_provider(&self, payload: &Value) -> Result<(), String> {
        let provider_id = provider_id_from_payload(payload).ok_or("missing provider_id")?;
        let ctx = self.context().ok_or("Providers aren't available yet.")?;
        let before = view::get_state(Some(&ctx)).await;
        let preset = before
            .providers
            .iter()
            .find(|preset| preset.id == provider_id)
            .ok_or_else(|| format!("No provider named {provider_id}."))?;
        let request = save_request_from_payload(&provider_id, payload);
        let result = match view::call::<ProviderStateRes>(&ctx, "save_provider", &request).await {
            Ok(state) => match request.api_key.as_deref() {
                Some(key) => {
                    let check = KeyCheck {
                        provider_id: &provider_id,
                        label: &preset.label,
                        was_ready: ready(preset),
                        key: key.trim(),
                    };
                    check.verify(&ctx, &state).await
                }
                None => Ok(connected_banner(&state, &provider_id, &preset.label)),
            },
            Err(error) => Err(reason(&error.to_string())),
        };
        self.report(&provider_id, &result);
        result.map(|_| ())
    }

    async fn test_provider(&self, payload: &Value) -> Result<(), String> {
        let provider_id = string(payload, "provider_id").ok_or("missing provider_id")?;
        let ctx = self.context().ok_or("Providers aren't available yet.")?;
        let result = run_test(&ctx, &provider_id)
            .await
            .map_err(|detail| reason(&detail));
        self.report(&provider_id, &result);
        result.map(|_| ())
    }

    async fn clear_provider_key(&self, payload: &Value) -> Result<(), String> {
        let provider_id = string(payload, "provider_id").ok_or("missing provider_id")?;
        let ctx = self.context().ok_or("Providers aren't available yet.")?;
        let request = json!({ "provider_id": &provider_id });
        if view::call::<Value>(&ctx, "clear_key", &request)
            .await
            .is_ok()
        {
            self.update_api_keys(|ui| {
                ui.selected = None;
                ui.notice = None;
            });
            return Ok(());
        }
        let message = "Could not disconnect this provider. Try again.".to_owned();
        self.report(&provider_id, &Err(message.clone()));
        Err(message)
    }
}

struct KeyCheck<'a> {
    provider_id: &'a str,
    label: &'a str,
    was_ready: bool,
    key: &'a str,
}

impl KeyCheck<'_> {
    async fn verify(&self, ctx: &Context, state: &ProviderStateRes) -> Result<String, String> {
        let Err(detail) = run_test(ctx, self.provider_id).await else {
            return Ok(connected_banner(state, self.provider_id, self.label));
        };
        let request = json!({ "provider_id": self.provider_id });
        let _ = view::call::<Value>(ctx, "clear_key", &request).await;
        let why = reason(&detail.replace(self.key, "***"));
        Err(if self.was_ready {
            format!(
                "{} didn't accept the new key, so it wasn't kept. {why} Add a working key to reconnect.",
                self.label
            )
        } else {
            format!("{} didn't accept that key: {why}", self.label)
        })
    }
}

async fn run_test(ctx: &Context, provider_id: &str) -> Result<String, String> {
    let request = TestProviderReq {
        provider_id: provider_id.to_owned(),
        model: None,
    };
    match view::call::<TestProviderRes>(ctx, "test_provider", &request).await {
        Ok(res) if res.ok => Ok(res.message),
        Ok(res) => Err(res.message),
        Err(error) => Err(error.to_string()),
    }
}

fn reason(detail: &str) -> String {
    let mut text = detail.lines().next().unwrap_or_default().trim();
    while let Some((_, rest)) = text
        .strip_prefix("plugin error [")
        .and_then(|rest| rest.split_once("]: "))
    {
        text = rest.trim_start();
    }
    let sentence = text.find(". ").map_or(text, |end| &text[..=end]).trim_end();
    if sentence.is_empty() {
        return "No reason given.".to_owned();
    }
    if sentence.chars().count() > DETAIL_LIMIT {
        let cut: String = sentence.chars().take(DETAIL_LIMIT + 1).collect();
        let head = match cut.rsplit_once(' ') {
            Some((head, _)) => head.to_owned(),
            None => sentence.chars().take(DETAIL_LIMIT).collect(),
        };
        return format!("{}…", head.trim_end_matches([' ', ',', ';', ':', '.']));
    }
    if sentence.ends_with(['.', '!', '?']) {
        sentence.to_owned()
    } else {
        format!("{sentence}.")
    }
}

fn string(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn field(payload: &Value, key: &str) -> Option<String> {
    payload
        .get("fields")
        .and_then(|fields| fields.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
}

fn submitted_text(payload: &Value) -> Option<String> {
    string(payload, "value")
        .or_else(|| string(payload, "text"))
        .filter(|text| !text.trim().is_empty())
}

fn provider_id_from_payload(payload: &Value) -> Option<String> {
    string(payload, "provider_id").or_else(|| {
        let field_id = string(payload, "field_id")?;
        field_id
            .strip_prefix("provider_api_key_")
            .or_else(|| field_id.strip_prefix("provider_base_url_"))
            .map(str::to_owned)
    })
}

fn save_request_from_payload(provider_id: &str, payload: &Value) -> SaveProviderReq {
    let key_field = key_field(provider_id);
    let url_field = url_field(provider_id);
    let field_id = string(payload, "field_id");
    let direct_key = field_id
        .as_deref()
        .filter(|id| *id == key_field)
        .and_then(|_| submitted_text(payload));
    let direct_url = field_id
        .as_deref()
        .filter(|id| *id == url_field)
        .and_then(|_| submitted_text(payload));
    SaveProviderReq {
        provider_id: provider_id.to_owned(),
        model: None,
        api_key: field(payload, &key_field).or(direct_key),
        base_url: field(payload, &url_field).or(direct_url),
    }
}

fn connected_banner(state: &ProviderStateRes, provider_id: &str, label: &str) -> String {
    let count = state
        .providers
        .iter()
        .find(|preset| preset.id == provider_id)
        .map_or(0, |preset| preset.models.len());
    if count > 0 {
        format!("Connected {label} — {count} models loaded.")
    } else {
        format!("Connected {label}.")
    }
}
