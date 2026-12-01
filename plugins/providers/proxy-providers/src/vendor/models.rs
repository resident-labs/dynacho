use dyna_accounts_contracts::ModelOption;
use serde::Deserialize;

use crate::http_client::{
    HttpMethod, HttpRequest, HttpTransport, OrderedHeaders, RedirectMode, USAGE_MAX_BODY_BYTES,
};
use crate::store::AccountRecord;
use crate::vendor::claude::{CLAUDE_CODE_VERSION, CLAUDE_USAGE_BETA};
use crate::vendor::codex::{
    CodexConfig, CodexHttpMethod, CodexHttpRequest, CodexTransport, resolve_chatgpt_account_id,
};
use crate::vendor::{VendorError, http_to_vendor_err};

const CLAUDE_ANTHROPIC_VERSION: &str = "2023-06-01";
const CODEX_MODELS_CLIENT_VERSION: &str = "0.104.0";

const CLAUDE_STATIC_MODELS: &[(&str, &str)] = &[
    ("claude-opus-4-6", "Claude Opus 4.6"),
    ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
    ("claude-opus-4-5", "Claude Opus 4.5"),
    ("claude-sonnet-4-5", "Claude Sonnet 4.5"),
    ("claude-haiku-4-5", "Claude Haiku 4.5"),
];

const CODEX_STATIC_MODELS: &[(&str, &str)] = &[
    ("gpt-5.3-codex", "GPT-5.3 Codex"),
    ("gpt-5.2-codex", "GPT-5.2 Codex"),
    ("gpt-5.1-codex-max", "GPT-5.1 Codex Max"),
    ("gpt-5.1-codex", "GPT-5.1 Codex"),
    ("gpt-5.1-codex-mini", "GPT-5.1 Codex Mini"),
];

#[derive(Deserialize)]
struct ClaudeModelsEnvelope {
    #[serde(default)]
    data: Vec<ClaudeModelEntry>,
}

#[derive(Deserialize)]
struct ClaudeModelEntry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct CodexModelsEnvelope {
    #[serde(default)]
    models: Vec<CodexModelEntry>,
    #[serde(default)]
    data: Vec<CodexModelEntry>,
}

#[derive(Deserialize)]
struct CodexModelEntry {
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
}

pub fn claude_static_models() -> Vec<ModelOption> {
    static_options(CLAUDE_STATIC_MODELS)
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

pub(crate) async fn fetch_claude_models(
    transport: &dyn HttpTransport,
    api_base: &str,
    account: &AccountRecord,
) -> Result<Vec<ModelOption>, VendorError> {
    if account.grant.access_token.is_empty() {
        return Err(VendorError::HttpStatus {
            status: 401,
            code: "unauthorized".to_owned(),
            message: "missing access token for claude models".to_owned(),
            retry_after_secs: None,
        });
    }
    let url = format!("{}/v1/models", api_base.trim_end_matches('/'));
    let mut headers = OrderedHeaders::new();
    headers.push("Accept", "application/json");
    headers.push(
        "Authorization",
        format!("Bearer {}", account.grant.access_token.expose()),
    );
    headers.push("anthropic-beta", CLAUDE_USAGE_BETA);
    headers.push("anthropic-version", CLAUDE_ANTHROPIC_VERSION);
    headers.push(
        "User-Agent",
        format!("claude-cli/{CLAUDE_CODE_VERSION} (external, cli)"),
    );
    let resp = transport
        .send(HttpRequest {
            method: HttpMethod::Get,
            url,
            headers,
            body: Vec::new(),
            redirect: RedirectMode::None,
            max_body_bytes: USAGE_MAX_BODY_BYTES,
        })
        .await
        .map_err(http_to_vendor_err)?;
    if resp.status != 200 {
        return Err(VendorError::HttpStatus {
            status: resp.status,
            code: "models_error".to_owned(),
            message: format!("models endpoint returned status {}", resp.status),
            retry_after_secs: resp.retry_after_secs(),
        });
    }
    parse_claude_models(&resp.body)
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
    let resp = transport
        .execute(CodexHttpRequest {
            method: CodexHttpMethod::Get,
            url,
            headers,
            body: Vec::new(),
            allow_redirects: false,
        })
        .await?;
    if resp.status != 200 {
        return Err(VendorError::HttpStatus {
            status: resp.status,
            code: "models_error".to_owned(),
            message: format!("models endpoint returned status {}", resp.status),
            retry_after_secs: None,
        });
    }
    parse_codex_models(&resp.body)
}

pub fn parse_claude_models(body: &[u8]) -> Result<Vec<ModelOption>, VendorError> {
    let parsed: ClaudeModelsEnvelope = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("claude models response: {e}")))?;
    Ok(parsed
        .data
        .into_iter()
        .filter_map(|entry| {
            let id = non_empty_trimmed(Some(entry.id.as_str()))?;
            let label = non_empty_trimmed(entry.display_name.as_deref());
            Some(ModelOption { id, label })
        })
        .collect())
}

pub fn parse_codex_models(body: &[u8]) -> Result<Vec<ModelOption>, VendorError> {
    let parsed: CodexModelsEnvelope = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("codex models response: {e}")))?;
    let items = if parsed.models.is_empty() {
        parsed.data
    } else {
        parsed.models
    };
    Ok(items
        .into_iter()
        .filter_map(|entry| {
            let id = non_empty_trimmed(entry.slug.as_deref())
                .or_else(|| non_empty_trimmed(entry.id.as_deref()))?;
            let label = non_empty_trimmed(entry.display_name.as_deref());
            Some(ModelOption { id, label })
        })
        .collect())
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
