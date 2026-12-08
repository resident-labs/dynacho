use std::sync::Arc;

use dyna_accounts_contracts::ReservedAccountId;
use nacho_contracts::providers::{DEFAULT_ACCOUNT_ID, ProviderErrorKind};
use nacho_kernel::{KernelError, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::add_key::{AddKeyRes, key_identity};
use crate::http_client::{HttpClientError, HttpRequest, HttpResponse, HttpTransport};
use crate::store::{AccountState, Vendor};
use crate::test_support::{TestHost, complete_req, seed_account};
use crate::vendor::opencode_go::OpenCodeGoAdapter;
use crate::vendor::{StubVendorAdapter, VendorAdapter};

const GOOD_KEY: &str = "sk-opencode-go-good-key-12345678";
const USAGE_BODY: &str = r#"{"usage":{"rolling":{"status":"ok","percent":12,"resetsAt":"2099-10-06T14:00:00Z"},"weekly":{"status":"ok","percent":0}}}"#;

struct UsageTransport {
    status: u16,
}

impl HttpTransport for UsageTransport {
    fn send<'a>(
        &'a self,
        _req: HttpRequest,
    ) -> nacho_kernel::BoxFuture<'a, Result<HttpResponse, HttpClientError>> {
        Box::pin(async move {
            Ok(HttpResponse {
                status: self.status,
                headers: Vec::new(),
                body: USAGE_BODY.as_bytes().to_vec(),
            })
        })
    }
}

async fn plugin_with_usage(status: u16) -> (TestHost, Arc<crate::DynaModelPoolPlugin>) {
    let host = TestHost::new().await;
    let adapter = OpenCodeGoAdapter::new(
        Arc::new(UsageTransport { status }) as Arc<dyn HttpTransport>,
        "https://opencode.test",
    )
    .with_context(host.capture_context());
    let plugin = host
        .plugin(vec![
            Arc::new(StubVendorAdapter::new(Vendor::Codex)) as Arc<dyn VendorAdapter>,
            Arc::new(adapter) as Arc<dyn VendorAdapter>,
        ])
        .await;
    (host, plugin)
}

async fn add_key(
    plugin: &crate::DynaModelPoolPlugin,
    body: Value,
) -> Result<AddKeyRes, KernelError> {
    plugin
        .invoke_service(
            crate::SERVICE_NAME,
            "add_key",
            Payload::json(&body).unwrap(),
        )
        .await?
        .parse_json()
}

#[tokio::test]
async fn a_good_key_gives_one_active_account_with_its_first_reading() {
    let (host, plugin) = plugin_with_usage(200).await;
    let res = add_key(
        &plugin,
        json!({"vendor": "opencode-go", "key": GOOD_KEY, "label": "  Ari's Go key  "}),
    )
    .await
    .unwrap();

    let accounts = host.accounts.accounts.lock().unwrap().clone();
    assert_eq!(accounts.len(), 1);
    let summary = &accounts[&res.account_id];
    assert_eq!(summary.id, res.account_id);
    assert_eq!(summary.state, AccountState::Active);
    assert_eq!(summary.label, "Ari's Go key");
    assert_eq!(summary.identity, key_identity(GOOD_KEY));
    assert_eq!(summary.identity.len(), 16);
    let creds = plugin.store().get_account(&res.account_id).unwrap().unwrap();
    assert_eq!(creds.grant.access_token.expose(), GOOD_KEY);
    assert!(creds.grant.refresh_token.is_empty());
    assert_eq!(creds.grant.expires_at, i64::MAX);
    assert_eq!(creds.vendor_meta_json, "{}");
    assert!(host.accounts.readings.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_same_key_twice_is_one_account_and_the_default_label_names_its_ending() {
    let (host, plugin) = plugin_with_usage(200).await;
    let first = add_key(&plugin, json!({"vendor": "opencode-go", "key": GOOD_KEY}))
        .await
        .unwrap();
    let second = add_key(
        &plugin,
        json!({"vendor": "opencode-go", "key": format!("  {GOOD_KEY}  ")}),
    )
    .await
    .unwrap();
    assert_eq!(first, second);
    let accounts = host.accounts.accounts.lock().unwrap().clone();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[&first.account_id].label, "OpenCode Go · key ending 5678");
    assert_ne!(
        add_key(
            &plugin,
            json!({"vendor": "opencode-go", "key": "sk-another-key-9999"})
        )
        .await
        .unwrap(),
        first
    );
}

#[tokio::test]
async fn a_key_matching_a_reserved_account_does_not_write_credentials_or_metadata() {
    let (host, plugin) = plugin_with_usage(200).await;
    let store = plugin.store();
    seed_account(
        &host,
        store,
        DEFAULT_ACCOUNT_ID,
        Vendor::OpenCodeGo,
        &key_identity(GOOD_KEY),
    )
    .await;
    let credentials = store.get_account(DEFAULT_ACCOUNT_ID).unwrap();
    let rows = host.accounts.accounts.lock().unwrap().clone();
    let writes = host.log.puts().len();
    let err = add_key(&plugin, json!({"vendor": "opencode-go", "key": GOOD_KEY}))
        .await
        .unwrap_err();
    let (code, message) = plugin_err(err);
    assert_eq!(code, ReservedAccountId::CODE);
    assert!(message.contains("Use a different key"));
    assert!(!message.contains(GOOD_KEY));
    assert_eq!(store.get_account(DEFAULT_ACCOUNT_ID).unwrap(), credentials);
    assert_eq!(host.log.puts().len(), writes);
    assert_eq!(*host.accounts.accounts.lock().unwrap(), rows);
}

#[tokio::test]
async fn a_rejected_key_is_invalid_key_and_never_appears_in_the_message() {
    let (host, plugin) = plugin_with_usage(401).await;
    let err = add_key(&plugin, json!({"vendor": "opencode-go", "key": GOOD_KEY}))
        .await
        .unwrap_err();
    let (code, message) = plugin_err(err);
    assert_eq!(code, "invalid_key");
    assert_eq!(
        message,
        "OpenCode Go didn't accept that key. Check the key and try again."
    );
    assert!(!message.contains(GOOD_KEY));
    assert!(host.accounts.accounts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_throttled_key_check_asks_to_retry_later_and_saves_nothing() {
    let (host, plugin) = plugin_with_usage(429).await;
    let writes = host.log.puts().len();
    let err = add_key(&plugin, json!({"vendor": "opencode-go", "key": GOOD_KEY}))
        .await
        .unwrap_err();
    let (code, message) = plugin_err(err);
    assert_eq!(code, ProviderErrorKind::RateLimited.code());
    assert_eq!(
        message,
        "OpenCode Go is limiting key checks right now. Wait a moment and try again."
    );
    assert!(!message.contains(GOOD_KEY));
    assert!(host.accounts.accounts.lock().unwrap().is_empty());
    assert_eq!(host.log.puts().len(), writes);
}

#[tokio::test]
async fn a_key_that_cannot_be_checked_says_opencode_go_was_unreachable() {
    for status in [503, 408] {
        let (host, plugin) = plugin_with_usage(status).await;
        let writes = host.log.puts().len();
        let err = add_key(&plugin, json!({"vendor": "opencode-go", "key": GOOD_KEY}))
            .await
            .unwrap_err();
        assert_eq!(
            plugin_err(err),
            (
                "network_error".to_owned(),
                "Couldn't reach OpenCode Go to check that key. Try again.".to_owned()
            )
        );
        assert!(host.accounts.accounts.lock().unwrap().is_empty());
        assert_eq!(host.log.puts().len(), writes);
    }
}

#[tokio::test]
async fn another_vendor_or_an_empty_key_is_refused_before_any_request() {
    let (_host, plugin) = plugin_with_usage(200).await;
    let err = add_key(&plugin, json!({"vendor": "codex", "key": GOOD_KEY}))
        .await
        .unwrap_err();
    let (code, message) = plugin_err(err);
    assert_eq!(code, "invalid_vendor");
    assert_eq!(message, "keys are added for OpenCode Go, not for Codex");
    let err = add_key(&plugin, json!({"vendor": "opencode-go", "key": "   "}))
        .await
        .unwrap_err();
    assert_eq!(
        plugin_err(err),
        ("invalid_key".to_owned(), "the key is empty".to_owned())
    );
}

fn plugin_err(err: KernelError) -> (String, String) {
    let KernelError::Plugin { code, message } = err else {
        panic!("expected a plugin error, got {err:?}");
    };
    (code, message)
}

#[test]
fn vendors_resolve_from_the_provider_id_alone() {
    let resolve = |provider: &str, model: &str| {
        crate::resolve_vendor(&complete_req(provider, model, "sess-1"))
    };
    assert_eq!(resolve("openai", "gpt-5.4").unwrap(), Vendor::Codex);
    assert_eq!(
        resolve("openai", "claude-haiku-5-5").unwrap(),
        Vendor::Codex
    );
    assert_eq!(
        resolve("opencode-go", "claude-haiku-5-5").unwrap(),
        Vendor::OpenCodeGo
    );
    assert_eq!(
        resolve("opencode-go", "qwen4-max").unwrap(),
        Vendor::OpenCodeGo
    );
    let rejected = [
        ("anthropic", "claude-sonnet-4"),
        ("claude", "claude-sonnet-4"),
        ("codex", "gpt-5.4"),
        ("service.dyna_model_pool", "gpt-6-luna"),
        ("OpenCode-Go", "glm-5.3"),
    ];
    for (provider, model) in rejected {
        let err = resolve(provider, model).unwrap_err();
        assert_eq!(
            plugin_err(err),
            (
                "unknown_vendor".to_owned(),
                format!("cannot resolve vendor for provider '{provider}' model '{model}'")
            )
        );
    }
}
