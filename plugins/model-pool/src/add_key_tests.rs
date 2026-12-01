use std::sync::Arc;

use nacho_kernel::{KernelError, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::add_key::{AddKeyRes, key_identity};
use crate::http_client::{HttpClientError, HttpRequest, HttpResponse, HttpTransport};
use crate::quota::now_unix_secs;
use crate::store::{AccountState, Vendor};
use crate::test_support::{TestHost, complete_req};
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
            Arc::new(StubVendorAdapter::new(Vendor::Claude)) as Arc<dyn VendorAdapter>,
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
    let (_host, plugin) = plugin_with_usage(200).await;
    let res = add_key(
        &plugin,
        json!({"vendor": "opencode-go", "key": GOOD_KEY, "label": "  Ari's Go key  "}),
    )
    .await
    .unwrap();

    let accounts = plugin
        .store()
        .list_accounts(Some(Vendor::OpenCodeGo))
        .unwrap();
    assert_eq!(accounts.len(), 1);
    let account = &accounts[0];
    assert_eq!(account.id, res.account_id);
    assert_eq!(account.state, AccountState::Active);
    assert_eq!(account.label, "Ari's Go key");
    assert_eq!(account.identity, key_identity(GOOD_KEY));
    assert_eq!(account.identity.len(), 16);
    assert_eq!(account.grant.access_token.expose(), GOOD_KEY);
    assert!(account.grant.refresh_token.is_empty());
    assert_eq!(account.grant.expires_at, i64::MAX);
    assert_eq!(account.vendor_meta_json, "{}");

    let reading = plugin
        .quota()
        .get_reading(&account.id, now_unix_secs())
        .unwrap()
        .expect("the first reading is published with the account");
    assert_eq!(reading.windows.len(), 2);
    assert_eq!(reading.windows[0].used_percent, 12.0);
}

#[tokio::test]
async fn the_same_key_twice_is_one_account_and_the_default_label_names_its_ending() {
    let (_host, plugin) = plugin_with_usage(200).await;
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
    let accounts = plugin
        .store()
        .list_accounts(Some(Vendor::OpenCodeGo))
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].label, "OpenCode Go · key ending 5678");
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
async fn a_rejected_key_is_invalid_key_and_never_appears_in_the_message() {
    let (_host, plugin) = plugin_with_usage(401).await;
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
    assert!(
        plugin
            .store()
            .list_accounts(Some(Vendor::OpenCodeGo))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_key_that_cannot_be_checked_says_opencode_go_was_unreachable() {
    let (_host, plugin) = plugin_with_usage(503).await;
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
}

#[tokio::test]
async fn another_vendor_or_an_empty_key_is_refused_before_any_request() {
    let (_host, plugin) = plugin_with_usage(200).await;
    for (vendor, named) in [("claude", "Claude"), ("codex", "Codex")] {
        let err = add_key(&plugin, json!({"vendor": vendor, "key": GOOD_KEY}))
            .await
            .unwrap_err();
        let (code, message) = plugin_err(err);
        assert_eq!(code, "invalid_vendor");
        assert_eq!(
            message,
            format!("keys are added for OpenCode Go, not for {named}")
        );
    }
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
    assert_eq!(
        resolve("anthropic", "claude-sonnet-4").unwrap(),
        Vendor::Claude
    );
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
