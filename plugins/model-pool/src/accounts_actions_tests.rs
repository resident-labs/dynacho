use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{
    ACCOUNTS_SNAPSHOT, AccountAction, AccountItem, AccountProvider, AccountState, AccountsSnapshot,
    PendingSignIn, ProviderCapability, REGISTER_ACCOUNT_SOURCE, SIGNIN_CANCEL, SIGNIN_FINISH,
    SIGNIN_START, SignInStep, WindowStatus,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::account_sources_tests::{GOOD_KEY, pool_with_opencode_usage};
use crate::accounts::{
    self, ACTION_CLEAR_LIMIT, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP,
    ACTION_SET_PREFERRED, ACTION_SIGNIN_FINISH, ACTION_SIGNIN_START,
};
use crate::store::Vendor;
use crate::test_support::{TestHost, ui_act, ui_render};
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

const CLI: &str = "service.dyna_agent_cli";

struct FakeSource {
    snapshot: Mutex<AccountsSnapshot>,
    calls: Mutex<Vec<(String, Value)>>,
}

impl FakeSource {
    fn new(accounts: Vec<AccountItem>) -> Self {
        Self {
            snapshot: Mutex::new(AccountsSnapshot {
                providers: vec![AccountProvider {
                    id: "mistral-vibe".to_owned(),
                    name: "Mistral Vibe".to_owned(),
                    icon: "wind".to_owned(),
                    service: CLI.to_owned(),
                    runtime_id: Some("agent-cli".to_owned()),
                    auth_kind: dyna_accounts_contracts::AuthKind::SignIn,
                    capabilities: vec![ProviderCapability::Preferred],
                }],
                accounts,
                ..AccountsSnapshot::default()
            }),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    fn answer(&self, method: &str, input: Value) -> Value {
        let mut snapshot = self.snapshot.lock().unwrap();
        match method {
            ACCOUNTS_SNAPSHOT => return serde_json::to_value(&*snapshot).unwrap(),
            SIGNIN_START => {
                let pending = PendingSignIn {
                    attempt_id: "att-vibe".to_owned(),
                    provider_id: "mistral-vibe".to_owned(),
                    reconnect_account_id: None,
                    step: SignInStep::BrowserPoll {
                        auth_url: "https://auth.example.test/vibe".to_owned(),
                        instructions: "Sign in in your browser.".to_owned(),
                    },
                };
                snapshot.pending_signin = Some(pending.clone());
                self.calls.lock().unwrap().push((method.to_owned(), input));
                return serde_json::to_value(pending).unwrap();
            }
            SIGNIN_FINISH | SIGNIN_CANCEL => snapshot.pending_signin = None,
            _ => {}
        }
        self.calls.lock().unwrap().push((method.to_owned(), input));
        json!({ "account_id": "vibe-1" })
    }
}

impl PluginInstance for FakeSource {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.agent-cli".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![CLI.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(CLI)?;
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
            let input = if input.body.is_empty() {
                Value::Null
            } else {
                input.parse_json()?
            };
            Payload::json(&self.answer(method, input))
        })
    }
}

fn vibe_account(
    id: &str,
    actions: &[AccountAction],
    usage: Option<Vec<WindowStatus>>,
) -> AccountItem {
    AccountItem {
        id: id.to_owned(),
        provider_id: "mistral-vibe".to_owned(),
        label: format!("Vibe {id}"),
        identity: "aria@example.com".to_owned(),
        state: AccountState::Active,
        state_detail: None,
        preferred: Some(false),
        serves: None,
        actions: actions.to_vec(),
        usage,
    }
}

async fn with_source(
    accounts: Vec<AccountItem>,
) -> (TestHost, Arc<DynaModelPoolPlugin>, Arc<FakeSource>) {
    let (host, plugin) = pool_with_opencode_usage(200).await;
    let source = Arc::new(FakeSource::new(accounts));
    host.kernel
        .register_plugin(
            Arc::clone(&source) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await
        .unwrap();
    plugin
        .invoke_service(
            SERVICE_NAME,
            REGISTER_ACCOUNT_SOURCE,
            Payload::json(&json!({ "service": CLI })).unwrap(),
        )
        .await
        .unwrap();
    (host, plugin, source)
}

#[tokio::test]
async fn a_browser_sign_in_from_another_source_opens_its_panel_and_finishes_there() {
    let (_host, plugin, source) = with_source(Vec::new()).await;
    let start = json!({ "service": CLI, "provider_id": "mistral-vibe" });
    assert!(ui_act(&plugin, ACTION_SIGNIN_START, start).await.ok);
    let page = ui_render(&plugin, accounts::SLOT).await;
    assert!(page.contains("https://auth.example.test/vibe"));
    assert!(page.contains("I've signed in"));
    let label = "dyna_accounts.att-vibe.label";
    let finish = json!({ "fields": { label: " Work " } });
    let res = ui_act(&plugin, ACTION_SIGNIN_FINISH, finish).await;
    assert!(res.ok, "{res:?}");
    let calls = source.calls();
    assert_eq!(calls[0].0, SIGNIN_START);
    assert_eq!(calls[0].1["provider_id"], "mistral-vibe");
    assert_eq!(calls[1].0, SIGNIN_FINISH);
    assert_eq!(calls[1].1["attempt_id"], "att-vibe");
    assert_eq!(calls[1].1["input"], "");
    assert_eq!(calls[1].1["label"], "Work");
    assert!(
        !ui_render(&plugin, accounts::SLOT)
            .await
            .contains("I've signed in")
    );
}

#[tokio::test]
async fn row_actions_go_to_the_account_s_own_source() {
    let actions = [AccountAction::Remove, AccountAction::ClearLimit];
    let (_host, plugin, source) = with_source(vec![vibe_account("v1", &actions, None)]).await;
    let target = json!({ "service": CLI, "account_id": "v1" });
    let prefer = json!({ "service": CLI, "account_id": "v1", "preferred": true });
    assert!(ui_act(&plugin, ACTION_SET_PREFERRED, prefer).await.ok);
    assert!(ui_act(&plugin, ACTION_CLEAR_LIMIT, target.clone()).await.ok);
    assert!(ui_act(&plugin, ACTION_REMOVE_ASK, target.clone()).await.ok);
    assert!(ui_act(&plugin, ACTION_REMOVE_KEEP, json!({})).await.ok);
    assert!(ui_act(&plugin, ACTION_REMOVE, json!({})).await.ok);
    assert!(ui_act(&plugin, ACTION_REMOVE_ASK, target).await.ok);
    let asked = ui_render(&plugin, accounts::SLOT).await;
    assert!(asked.contains("account-v1-keep"));
    assert!(ui_act(&plugin, ACTION_REMOVE, json!({})).await.ok);
    let methods: Vec<String> = source.calls().into_iter().map(|(m, _)| m).collect();
    assert_eq!(
        methods,
        [
            "account_set_preferred",
            "account_clear_limit",
            "account_remove"
        ]
    );
    assert_eq!(
        source.calls()[0].1,
        json!({ "account_id": "v1", "preferred": true })
    );
    assert_eq!(source.calls()[2].1, json!({ "account_id": "v1" }));
}

#[tokio::test]
async fn an_action_naming_an_unregistered_service_is_refused_and_says_so() {
    let (_host, plugin, source) = with_source(Vec::new()).await;
    let target = json!({ "service": "service.elsewhere", "account_id": "x" });
    let res = ui_act(&plugin, ACTION_CLEAR_LIMIT, target).await;
    assert!(!res.ok);
    assert!(res.message.unwrap().contains("not an account source"));
    assert!(source.calls().is_empty());
    let page = ui_render(&plugin, accounts::SLOT).await;
    assert!(page.contains("service.elsewhere is not an account source"));
}

#[tokio::test]
async fn an_opencode_go_key_is_added_from_its_panel_with_its_label() {
    let (_host, plugin) = pool_with_opencode_usage(200).await;
    let start = json!({ "service": SERVICE_NAME, "provider_id": "opencode-go" });
    assert!(ui_act(&plugin, ACTION_SIGNIN_START, start).await.ok);
    let page = ui_render(&plugin, accounts::SLOT).await;
    assert!(page.contains("\"masked\":true"));
    let attempt = plugin
        .own_accounts_snapshot()
        .unwrap()
        .pending_signin
        .unwrap()
        .attempt_id;
    let key = accounts::input_field(&attempt);
    let label = format!("dyna_accounts.{attempt}.label");
    let finish = json!({ "fields": { key: GOOD_KEY, label: "Work Go" } });
    let res = ui_act(&plugin, ACTION_SIGNIN_FINISH, finish).await;
    assert!(res.ok, "{res:?}");
    let accounts = plugin
        .store()
        .list_accounts(Some(Vendor::OpenCodeGo))
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].label, "Work Go");
}

#[tokio::test]
async fn home_shows_usage_only_for_source_accounts_that_report_it() {
    let window = WindowStatus {
        name: "daily".to_owned(),
        model: None,
        used_percent: 40.0,
        elapsed_percent: None,
        reset_at: None,
    };
    let accounts = vec![
        vibe_account("metered", &[AccountAction::ClearLimit], Some(vec![window])),
        vibe_account("silent", &[], None),
    ];
    let (_host, plugin, _source) = with_source(accounts).await;
    let card = ui_render(&plugin, "home_cards").await;
    assert!(card.contains("Vibe metered"));
    assert!(card.contains("\"value\":40"));
    assert!(card.contains("\"Limited\""));
    assert!(!card.contains("Vibe silent"));
}
