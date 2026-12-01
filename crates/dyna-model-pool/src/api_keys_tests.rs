use std::sync::{Arc, Mutex};

use nacho_contracts::providers::{KeySource, ProviderPreset, ProviderStateRes, TestProviderRes};
use nacho_contracts::services;
use nacho_contracts::ui::UiActionRes;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::accounts::{self, AccountsView};
use crate::api_keys::Summary;
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

fn preset(id: &str, label: &str, requires_key: bool) -> ProviderPreset {
    ProviderPreset {
        id: id.to_owned(),
        plugin_id: format!("nacho.provider.{id}"),
        service: String::new(),
        label: label.to_owned(),
        icon: None,
        protocol: "openai".to_owned(),
        default_base_url: format!("https://{id}.example.test/v1"),
        requires_key,
        env_var: None,
        models: vec!["model-a".to_owned(), "model-b".to_owned()],
        key_source: KeySource::Missing,
        base_url_override: None,
        masked_key: None,
        model_reasoning_levels: Default::default(),
        model_vision: Default::default(),
    }
}

fn provider_state() -> ProviderStateRes {
    ProviderStateRes {
        providers: vec![
            preset("openai", "OpenAI", true),
            preset("anthropic", "Anthropic", true),
            preset("ollama", "Ollama", false),
        ],
        active_provider_id: String::new(),
        active_model: String::new(),
        active_reasoning_effort: None,
        active_reasoning_levels: Vec::new(),
        active_supports_vision: false,
        ready: false,
    }
}

struct FakeProviders {
    state: Mutex<ProviderStateRes>,
    test: Mutex<TestProviderRes>,
    calls: Mutex<Vec<(String, Value)>>,
}

impl FakeProviders {
    fn new(test_ok: bool, test_message: &str) -> Self {
        Self {
            state: Mutex::new(provider_state()),
            test: Mutex::new(TestProviderRes {
                ok: test_ok,
                message: test_message.to_owned(),
            }),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn methods(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .collect()
    }

    fn handle(&self, method: &str, input: Value) -> Result<Value, KernelError> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), input.clone()));
        let mut state = self.state.lock().unwrap();
        let id = input["provider_id"].as_str().unwrap_or_default().to_owned();
        match method {
            "save_provider" => {
                let Some(key) = input["api_key"].as_str() else {
                    return Err(KernelError::plugin(
                        "missing_key",
                        "Enter an API key to connect OpenAI.",
                    ));
                };
                let preset = state.providers.iter_mut().find(|p| p.id == id).unwrap();
                preset.key_source = KeySource::Stored;
                preset.masked_key = Some(format!("{}…", &key[..3]));
            }
            "clear_key" => {
                let preset = state.providers.iter_mut().find(|p| p.id == id).unwrap();
                preset.key_source = KeySource::Missing;
                preset.masked_key = None;
            }
            "test_provider" => {
                return Ok(serde_json::to_value(&*self.test.lock().unwrap()).unwrap());
            }
            _ => {}
        }
        Ok(serde_json::to_value(&*state).unwrap())
    }
}

impl PluginInstance for FakeProviders {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.providers".to_owned(),
            version: "0.0.0".to_owned(),
            provides: vec![services::PROVIDERS.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::PROVIDERS)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let input: Value = input.parse_json().unwrap_or(Value::Null);
            Payload::json(&self.handle(method, input)?)
        })
    }
}

async fn kernel(providers: Arc<FakeProviders>) -> Kernel {
    let kernel = Kernel::new();
    kernel
        .register_plugin(providers, Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(
            Arc::new(DynaModelPoolPlugin::in_memory().unwrap()),
            Payload::empty(),
        )
        .await
        .unwrap();
    kernel
}

async fn act(kernel: &Kernel, action_id: &str, payload: Value) -> UiActionRes {
    let req = json!({
        "surface_id": "dyna.model-pool.accounts",
        "plugin_id": "dyna.model-pool",
        "service": SERVICE_NAME,
        "action_id": action_id,
        "payload": payload,
    });
    kernel
        .call_service(SERVICE_NAME, "ui_action", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn page(kernel: &Kernel) -> String {
    let out = kernel
        .call_service(
            SERVICE_NAME,
            "render_ui",
            Payload::json(&json!({ "slot": accounts::SLOT })).unwrap(),
        )
        .await
        .unwrap();
    String::from_utf8(out.body).unwrap()
}

fn key_payload(key: &str) -> Value {
    json!({
        "provider_id": "openai",
        "fields": { "provider_api_key_openai": key },
    })
}

#[test]
fn accounts_ends_with_one_api_providers_row_showing_the_connected_count() {
    let view = AccountsView {
        accounts: Vec::new(),
        signin: Default::default(),
        api: Summary {
            connected: 2,
            total: 8,
        },
    };
    let page = serde_json::to_string(&accounts::surface(&view)).unwrap();
    let available = page.find("AVAILABLE").unwrap();
    let api = page.find("API KEYS").unwrap();
    assert!(available < api);
    assert!(page.contains("API providers"));
    assert!(page.contains("2 of 8 connected"));
    assert!(page.contains("model_pool.api_providers_open"));
    assert!(!page.contains("provider_api_key_"));
}

#[tokio::test]
async fn opening_the_row_shows_the_provider_list_with_a_way_back() {
    let providers = Arc::new(FakeProviders::new(true, "Connected — model-a"));
    let kernel = kernel(providers).await;
    assert!(page(&kernel).await.contains("None connected · 3 available"));
    assert!(
        act(&kernel, "model_pool.api_providers_open", json!({}))
            .await
            .ok
    );
    let list = page(&kernel).await;
    assert!(list.contains("model_pool.api_providers_close"));
    assert!(list.contains("AVAILABLE"));
    assert!(list.contains("API key required"));
    assert!(list.contains("Local endpoint"));
    assert!(!list.contains("CONNECTED"));
    assert!(!list.contains("Default model"));
    assert!(!list.contains("set_model"));
    assert!(
        act(&kernel, "model_pool.api_providers_close", json!({}))
            .await
            .ok
    );
    assert!(page(&kernel).await.contains("API KEYS"));
}

#[tokio::test]
async fn selecting_a_provider_opens_its_key_form() {
    let kernel = kernel(Arc::new(FakeProviders::new(true, "ok"))).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    act(
        &kernel,
        "model_pool.api_provider_select",
        json!({ "provider_id": "openai" }),
    )
    .await;
    let list = page(&kernel).await;
    assert!(list.contains("provider_api_key_openai"));
    assert!(list.contains("Paste API key..."));
    assert!(list.contains("model_pool.api_provider_save"));
    assert!(!list.contains("provider_api_key_anthropic"));
}

#[tokio::test]
async fn a_working_key_connects_the_provider() {
    let providers = Arc::new(FakeProviders::new(true, "Connected — model-a"));
    let kernel = kernel(Arc::clone(&providers)).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    let res = act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload("sk-good"),
    )
    .await;
    assert!(res.ok);
    assert_eq!(
        providers.methods(),
        vec!["get_state", "save_provider", "test_provider"]
    );
    let list = page(&kernel).await;
    assert!(list.contains("CONNECTED · 1"));
    assert!(list.contains("Connected OpenAI — 2 models loaded."));
    assert!(list.contains("2 models · sk-…"));
    assert!(list.contains("Test connection"));
    assert!(list.contains("model_pool.api_provider_clear"));
}

#[tokio::test]
async fn a_refused_key_is_removed_and_the_reason_shows_in_the_form() {
    let providers = Arc::new(FakeProviders::new(false, "Invalid API key"));
    let kernel = kernel(Arc::clone(&providers)).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    let res = act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload("sk-bad"),
    )
    .await;
    assert!(!res.ok);
    assert!(providers.methods().contains(&"clear_key".to_owned()));
    let list = page(&kernel).await;
    assert!(list.contains("OpenAI didn't accept that key: Invalid API key."));
    assert!(list.contains("\"tone\":\"danger\""));
    assert!(list.contains("provider_api_key_openai"));
    assert!(!list.contains("CONNECTED"));
}

#[tokio::test]
async fn connecting_without_a_key_shows_the_providers_own_message() {
    let providers = Arc::new(FakeProviders::new(true, "ok"));
    let kernel = kernel(Arc::clone(&providers)).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    let res = act(
        &kernel,
        "model_pool.api_provider_save",
        json!({ "provider_id": "openai", "fields": { "provider_api_key_openai": "  " } }),
    )
    .await;
    assert!(!res.ok);
    assert!(!providers.methods().contains(&"test_provider".to_owned()));
    let list = page(&kernel).await;
    assert!(list.contains("Enter an API key to connect OpenAI."));
    assert!(!list.contains("plugin error"));
}

#[tokio::test]
async fn disconnecting_moves_the_provider_back_to_available() {
    let providers = Arc::new(FakeProviders::new(true, "ok"));
    let kernel = kernel(Arc::clone(&providers)).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload("sk-good"),
    )
    .await;
    let res = act(
        &kernel,
        "model_pool.api_provider_clear",
        json!({ "provider_id": "openai" }),
    )
    .await;
    assert!(res.ok);
    let list = page(&kernel).await;
    assert!(!list.contains("CONNECTED"));
    assert!(!list.contains("provider_api_key_openai"));
}

#[tokio::test]
async fn openais_refusal_shows_only_its_first_sentence() {
    let detail = "plugin error [http_status]: Incorrect API key provided: sk-fake-************cdef. \
                  You can find your API key at https://platform.openai.com/account/api-keys. (HTTP 401)";
    let kernel = kernel(Arc::new(FakeProviders::new(false, detail))).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload("sk-fake-0123456789abcdef"),
    )
    .await;
    let list = page(&kernel).await;
    assert!(list.contains(
        "\"OpenAI didn't accept that key: Incorrect API key provided: sk-fake-************cdef.\""
    ));
    assert!(!list.contains("plugin error"));
    assert!(!list.contains("platform.openai.com"));
}

#[tokio::test]
async fn a_long_provider_error_is_cut_at_a_word() {
    let detail = format!("{}\nsecond line", "word ".repeat(100));
    let kernel = kernel(Arc::new(FakeProviders::new(false, &detail))).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload("sk-bad"),
    )
    .await;
    let list = page(&kernel).await;
    let words = ["word"; 32].join(" ");
    assert!(list.contains(&format!("key: {words}…\"")));
    assert!(!list.contains("second line"));
}

#[tokio::test]
async fn a_refused_replacement_key_is_not_kept() {
    let providers = Arc::new(FakeProviders::new(true, "Connected — model-a"));
    let kernel = kernel(Arc::clone(&providers)).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload("sk-good"),
    )
    .await;
    *providers.test.lock().unwrap() = TestProviderRes {
        ok: false,
        message: "Incorrect API key provided.".to_owned(),
    };
    let res = act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload("sk-typo"),
    )
    .await;
    assert!(!res.ok);
    assert_eq!(
        providers.methods().last().map(String::as_str),
        Some("clear_key")
    );
    let list = page(&kernel).await;
    assert!(list.contains(
        "OpenAI didn't accept the new key, so it wasn't kept. Incorrect API key provided. \
         Add a working key to reconnect."
    ));
    assert!(!list.contains("CONNECTED"));
}

#[tokio::test]
async fn the_entered_key_is_masked_in_the_reason() {
    let detail =
        "request to https://gemini.example.test/v1/models?key=sk-leak-12345 failed with 400";
    let kernel = kernel(Arc::new(FakeProviders::new(false, detail))).await;
    act(&kernel, "model_pool.api_providers_open", json!({})).await;
    act(
        &kernel,
        "model_pool.api_provider_save",
        key_payload(" sk-leak-12345 "),
    )
    .await;
    let list = page(&kernel).await;
    assert!(list.contains("models?key=*** failed with 400."));
    assert!(!list.contains("sk-leak-12345"));
}
