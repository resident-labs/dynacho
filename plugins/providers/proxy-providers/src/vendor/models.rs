use std::collections::HashSet;
use std::time::Duration;

use dyna_accounts_contracts::ModelOption;
use serde::Deserialize;

use crate::store::AccountRecord;
use crate::vendor::VendorError;
use crate::vendor::codex::{
    CodexConfig, CodexHttpMethod, CodexHttpRequest, CodexTransport, resolve_chatgpt_account_id,
};

const CODEX_MODELS_TIMEOUT: Duration = Duration::from_secs(5);
const CODEX_MODELS_CLIENT_VERSION: &str = "0.174.0";

const CODEX_STATIC_MODELS: &[(&str, &str)] = &[
    ("gpt-5.3-codex", "GPT-5.3 Codex"),
    ("gpt-5.2-codex", "GPT-5.2 Codex"),
    ("gpt-5.1-codex-max", "GPT-5.1 Codex Max"),
    ("gpt-5.1-codex", "GPT-5.1 Codex"),
    ("gpt-5.1-codex-mini", "GPT-5.1 Codex Mini"),
];

#[derive(Deserialize)]
struct CodexModelsEnvelope {
    models: Option<serde_json::Value>,
    data: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct CodexModelEntry {
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    display_name: Option<serde_json::Value>,
    #[serde(default)]
    visibility: Option<serde_json::Value>,
}

pub fn codex_static_models() -> Vec<ModelOption> {
    static_options(CODEX_STATIC_MODELS)
}

fn static_options(entries: &[(&str, &str)]) -> Vec<ModelOption> {
    entries
        .iter()
        .map(|&(id, label)| ModelOption {
            id: id.to_owned(),
            label: Some(label.to_owned()),
        })
        .collect()
}

pub(crate) async fn fetch_codex_models(
    transport: &dyn CodexTransport,
    config: &CodexConfig,
    account: &AccountRecord,
) -> Result<Vec<ModelOption>, VendorError> {
    if account.grant.access_token.is_empty() {
        return Err(VendorError::HttpStatus {
            status: 401,
            code: "unauthorized".to_owned(),
            message: "missing access token for codex models".to_owned(),
            retry_after_secs: None,
        });
    }
    let url = format!(
        "{}/models?client_version={CODEX_MODELS_CLIENT_VERSION}",
        config.base_url.trim_end_matches('/')
    );
    let mut headers = vec![
        (
            "Authorization".to_owned(),
            format!("Bearer {}", account.grant.access_token.expose()),
        ),
        ("Accept".to_owned(), "application/json".to_owned()),
        ("originator".to_owned(), config.originator.clone()),
        ("User-Agent".to_owned(), config.user_agent.clone()),
    ];
    if let Some(account_id) = resolve_chatgpt_account_id(&account.vendor_meta_json) {
        headers.push(("ChatGPT-Account-Id".to_owned(), account_id));
    }
    let request = CodexHttpRequest {
        method: CodexHttpMethod::Get,
        url,
        headers,
        body: Vec::new(),
        allow_redirects: false,
    };
    let resp = tokio::time::timeout(CODEX_MODELS_TIMEOUT, async {
        let resp = transport.execute_stream(request).await?;
        if resp.status != 200 {
            return Err(VendorError::HttpStatus {
                status: resp.status,
                code: "models_error".to_owned(),
                message: format!("models endpoint returned status {}", resp.status),
                retry_after_secs: None,
            });
        }
        resp.collect().await
    })
    .await
    .map_err(|_| VendorError::Network("codex models request timed out".to_owned()))??;
    parse_codex_models(&resp.body)
}

pub fn parse_codex_models(body: &[u8]) -> Result<Vec<ModelOption>, VendorError> {
    let parsed: CodexModelsEnvelope = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("codex models response: {e}")))?;
    let models = usable_models(parsed.models);
    if models.is_empty() {
        Ok(usable_models(parsed.data))
    } else {
        Ok(models)
    }
}

fn usable_models(field: Option<serde_json::Value>) -> Vec<ModelOption> {
    let Some(serde_json::Value::Array(rows)) = field else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    rows.into_iter()
        .filter(serde_json::Value::is_object)
        .filter_map(|row| serde_json::from_value::<CodexModelEntry>(row).ok())
        .filter_map(|entry| {
            if matches!(
                entry
                    .visibility
                    .as_ref()
                    .and_then(serde_json::Value::as_str),
                Some("hide" | "none")
            ) {
                return None;
            }
            let id = non_empty_trimmed(entry.slug.as_deref())
                .or_else(|| non_empty_trimmed(entry.id.as_deref()))?;
            if !seen.insert(id.clone()) {
                return None;
            }
            let label = non_empty_trimmed(
                entry.display_name.as_ref().and_then(serde_json::Value::as_str),
            );
            Some(ModelOption { id, label })
        })
        .collect()
}

pub fn derive_model_label(id: &str) -> Option<String> {
    let parts: Vec<String> = id
        .trim()
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(format_model_token)
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn format_model_token(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "glm" => "GLM".to_owned(),
        "gpt" => "GPT".to_owned(),
        "minimax" => "MiniMax".to_owned(),
        "deepseek" => "DeepSeek".to_owned(),
        "qwen" => "Qwen".to_owned(),
        _ => title_case_token(&lower),
    }
}

fn title_case_token(token: &str) -> String {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(token.len());
    for ch in first.to_uppercase() {
        out.push(ch);
    }
    out.push_str(chars.as_str());
    out
}
