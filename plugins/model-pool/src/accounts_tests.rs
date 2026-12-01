use dyna_accounts_contracts::{
    AccountAction, AccountItem, AccountProvider, AccountState, AccountsSnapshot, PendingSignIn,
    ProviderCapability, SignInStep,
};

use crate::SERVICE_NAME;
use crate::accounts::{self, AccountRef, AccountsUi, AccountsView};
use crate::home_card;

const CLI: &str = "service.dyna_agent_cli";

fn provider(id: &str, name: &str, service: &str) -> AccountProvider {
    AccountProvider {
        id: id.to_owned(),
        name: name.to_owned(),
        icon: "sparkles".to_owned(),
        service: service.to_owned(),
        runtime_id: None,
        auth_kind: dyna_accounts_contracts::AuthKind::SignIn,
        capabilities: vec![ProviderCapability::Preferred],
    }
}

fn item(
    id: &str,
    provider_id: &str,
    state: AccountState,
    actions: &[AccountAction],
) -> AccountItem {
    AccountItem {
        id: id.to_owned(),
        provider_id: provider_id.to_owned(),
        label: format!("Label {id}"),
        identity: "aria@example.com".to_owned(),
        state,
        state_detail: None,
        preferred: Some(false),
        serves: None,
        actions: actions.to_vec(),
        usage: None,
    }
}

fn pool(accounts: Vec<AccountItem>) -> AccountsSnapshot {
    AccountsSnapshot {
        providers: vec![
            provider("anthropic", "Claude", SERVICE_NAME),
            provider("openai", "ChatGPT", SERVICE_NAME),
            provider("opencode-go", "OpenCode Go", SERVICE_NAME),
        ],
        accounts,
        ..AccountsSnapshot::default()
    }
}

fn cli(accounts: Vec<AccountItem>) -> AccountsSnapshot {
    AccountsSnapshot {
        providers: vec![
            provider("antigravity", "Antigravity", CLI),
            provider("mistral-vibe", "Mistral Vibe", CLI),
        ],
        accounts,
        ..AccountsSnapshot::default()
    }
}

fn render(sources: Vec<AccountsSnapshot>, ui: AccountsUi) -> String {
    let view = AccountsView { sources, ui };
    serde_json::to_string(&accounts::surface(&view)).unwrap()
}

fn pending(provider_id: &str, reconnect: Option<&str>, step: SignInStep) -> Option<PendingSignIn> {
    Some(PendingSignIn {
        attempt_id: "att-1".to_owned(),
        provider_id: provider_id.to_owned(),
        reconnect_account_id: reconnect.map(str::to_owned),
        step,
    })
}

fn api_key_step() -> SignInStep {
    SignInStep::ApiKey {
        instructions: "Paste an OpenCode Go API key.".to_owned(),
        placeholder: "Paste OpenCode Go API key".to_owned(),
        label_placeholder: "Optional label".to_owned(),
    }
}

#[test]
fn every_source_s_providers_are_available_and_accounts_from_both_are_connected() {
    let page = render(
        vec![
            pool(vec![item("a", "anthropic", AccountState::Active, &[])]),
            cli(vec![item("b", "antigravity", AccountState::Active, &[])]),
        ],
        AccountsUi::default(),
    );
    assert!(page.contains("Sign in to your accounts or add OpenCode Go keys."));
    assert!(page.contains("CONNECTED · 2"));
    for id in [
        "anthropic",
        "openai",
        "opencode-go",
        "antigravity",
        "mistral-vibe",
    ] {
        assert!(page.contains(&format!("connect-{id}")), "{id}");
    }
    assert!(page.contains("Claude · aria@example.com"));
    assert!(page.contains("Antigravity · aria@example.com"));
    assert!(page.contains(&format!("\"service\":\"{CLI}\"")));
    assert!(page.contains("Add an API key"));
}

#[test]
fn the_page_without_accounts_has_no_connected_group() {
    let page = render(vec![pool(Vec::new())], AccountsUi::default());
    assert!(!page.contains("CONNECTED"));
    assert!(page.contains("AVAILABLE"));
    assert!(page.contains(accounts::ACTION_SIGNIN_START));
    assert!(!page.contains("dyna_accounts."));
}

#[test]
fn a_state_detail_replaces_the_identity_and_states_read_as_words() {
    let mut limited = item("b", "antigravity", AccountState::Active, &[]);
    limited.state_detail = Some("limit reached, resumes 14:05".to_owned());
    let expired = item("c", "anthropic", AccountState::SignInExpired, &[]);
    let page = render(
        vec![pool(vec![expired]), cli(vec![limited])],
        AccountsUi::default(),
    );
    assert!(page.contains("limit reached, resumes 14:05"));
    assert!(!page.contains("Antigravity · aria@example.com"));
    assert!(page.contains("Signed out"));
    assert!(!page.contains("sign_in_expired"));
}

#[test]
fn empty_or_blank_identity_renders_only_the_provider_name() {
    let mut agy_empty = item("a", "antigravity", AccountState::Active, &[]);
    agy_empty.identity = String::new();
    let mut vibe_blank = item("v", "mistral-vibe", AccountState::Active, &[]);
    vibe_blank.identity = "   ".to_owned();
    let page = render(
        vec![cli(vec![agy_empty, vibe_blank])],
        AccountsUi::default(),
    );
    let connected = page.split("AVAILABLE").next().unwrap();
    assert!(connected.contains("\"value\":\"Antigravity\""));
    assert!(connected.contains("\"value\":\"Mistral Vibe\""));
    assert!(!connected.contains("Antigravity ·"));
    assert!(!connected.contains("Mistral Vibe ·"));

    let agy_email = item("a2", "antigravity", AccountState::Active, &[]);
    let vibe_email = item("v2", "mistral-vibe", AccountState::Active, &[]);
    let with_email = render(
        vec![cli(vec![agy_email, vibe_email])],
        AccountsUi::default(),
    );
    assert!(with_email.contains("Antigravity · aria@example.com"));
    assert!(with_email.contains("Mistral Vibe · aria@example.com"));
}

#[test]
fn only_accounts_offering_reconnect_start_a_reconnect_and_keys_say_replace_key() {
    let page = render(
        vec![pool(vec![
            item(
                "ok",
                "anthropic",
                AccountState::Active,
                &[AccountAction::Remove],
            ),
            item(
                "old",
                "anthropic",
                AccountState::Quarantined,
                &[AccountAction::Reconnect],
            ),
            item(
                "key",
                "opencode-go",
                AccountState::Quarantined,
                &[AccountAction::Reconnect],
            ),
        ])],
        AccountsUi::default(),
    );
    assert!(page.contains("\"reconnect_account_id\":\"old\""));
    assert!(page.contains("\"reconnect_account_id\":\"key\""));
    assert!(!page.contains("\"reconnect_account_id\":\"ok\""));
    assert!(page.contains("\"Replace key\""));
    assert!(page.contains("\"Reconnect\""));
}

#[test]
fn rows_offer_prefer_try_again_and_remove_where_the_account_allows_them() {
    let mut preferred = item(
        "p",
        "antigravity",
        AccountState::Active,
        &[AccountAction::Remove],
    );
    preferred.preferred = Some(true);
    preferred.serves = Some(vec!["dyna".to_owned()]);
    let limited = item(
        "l",
        "antigravity",
        AccountState::Active,
        &[AccountAction::ClearLimit],
    );
    let page = render(vec![cli(vec![preferred, limited])], AccountsUi::default());
    assert!(page.contains("\"id\":\"account-p-prefer\""));
    assert!(page.contains("\"Preferred\""));
    assert!(page.contains("\"preferred\":false"));
    assert!(page.contains("\"Prefer\""));
    assert!(page.contains("\"preferred\":true"));
    assert!(page.contains("\"id\":\"account-l-try-again\""));
    assert!(page.contains(accounts::ACTION_CLEAR_LIMIT));
    assert!(!page.contains("account-p-try-again"));
    assert!(page.contains("\"id\":\"account-p-remove-ask\""));
    assert!(!page.contains("account-l-remove-ask"));
    assert!(page.contains("\"dyna\""));
}

#[test]
fn unhealthy_accounts_hide_prefer_unless_already_preferred() {
    let expired = item(
        "exp",
        "antigravity",
        AccountState::SignInExpired,
        &[AccountAction::Reconnect, AccountAction::Remove],
    );
    let quarantined = item(
        "quar",
        "antigravity",
        AccountState::Quarantined,
        &[AccountAction::Reconnect, AccountAction::Remove],
    );
    let mut expired_preferred = item(
        "expp",
        "antigravity",
        AccountState::SignInExpired,
        &[AccountAction::Reconnect, AccountAction::Remove],
    );
    expired_preferred.preferred = Some(true);
    let active = item("ok", "antigravity", AccountState::Active, &[]);
    let page = render(
        vec![cli(vec![expired, quarantined, expired_preferred, active])],
        AccountsUi::default(),
    );
    assert!(!page.contains("account-exp-prefer"));
    assert!(!page.contains("account-quar-prefer"));
    assert!(page.contains("\"id\":\"account-expp-prefer\""));
    assert!(page.contains("\"Preferred\""));
    assert!(page.contains("\"id\":\"account-ok-prefer\""));
    assert!(page.contains("\"Prefer\""));
}

#[test]
fn an_active_account_with_a_spent_window_reads_as_spent() {
    let mut spent = item("s", "opencode-go", AccountState::Active, &[]);
    spent.usage = Some(vec![dyna_accounts_contracts::WindowStatus {
        name: "monthly".to_owned(),
        model: None,
        used_percent: 100.0,
        elapsed_percent: None,
        reset_at: None,
    }]);
    let page = render(vec![pool(vec![spent])], AccountsUi::default());
    assert!(page.contains("\"Spent\""));
    assert!(!page.contains("\"Active\""));
}

#[test]
fn an_active_account_that_can_try_again_reads_as_limited() {
    let limited = item(
        "l",
        "antigravity",
        AccountState::Active,
        &[AccountAction::ClearLimit],
    );
    let page = render(vec![cli(vec![limited])], AccountsUi::default());
    assert!(page.contains("\"Limited\""));
    assert!(!page.contains("\"Active\""));
}

#[test]
fn row_actions_run_state_first_then_prefer_then_remove_last() {
    let actions = [
        AccountAction::ClearLimit,
        AccountAction::Reconnect,
        AccountAction::Remove,
    ];
    let page = render(
        vec![cli(vec![item(
            "x",
            "antigravity",
            AccountState::Active,
            &actions,
        )])],
        AccountsUi::default(),
    );
    let order: Vec<usize> = [
        "account-x-try-again",
        "\"Reconnect\"",
        "chevron-right",
        "account-x-prefer",
        "account-x-remove-ask",
    ]
    .iter()
    .map(|needle| page.find(needle).unwrap())
    .collect();
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");
}

#[test]
fn the_remove_confirm_ends_the_row_with_keep_then_remove() {
    let actions = [AccountAction::Reconnect, AccountAction::Remove];
    let ui = AccountsUi {
        removing: Some(AccountRef {
            service: CLI.to_owned(),
            account_id: "x".to_owned(),
        }),
        ..AccountsUi::default()
    };
    let page = render(
        vec![cli(vec![item(
            "x",
            "antigravity",
            AccountState::Active,
            &actions,
        )])],
        ui,
    );
    let chevron = page.find("chevron-right").unwrap();
    let keep = page.find("account-x-keep").unwrap();
    let remove = page.find("\"id\":\"account-x-remove\"").unwrap();
    assert!(chevron < keep && keep < remove);
    assert!(!page.contains("account-x-prefer"));
}

#[test]
fn remove_asks_before_it_removes() {
    let rows = vec![item(
        "p",
        "antigravity",
        AccountState::Active,
        &[AccountAction::Remove],
    )];
    let ui = AccountsUi {
        removing: Some(AccountRef {
            service: CLI.to_owned(),
            account_id: "p".to_owned(),
        }),
        ..AccountsUi::default()
    };
    let page = render(vec![cli(rows)], ui);
    assert!(page.contains("\"id\":\"account-p-keep\""));
    assert!(page.contains("\"id\":\"account-p-remove\""));
    assert!(page.contains("\"variant\":\"danger\""));
    assert!(!page.contains("account-p-remove-ask"));
}

#[test]
fn an_oauth_link_panel_has_the_link_a_paste_box_and_finish() {
    let mut source = cli(Vec::new());
    source.pending_signin = pending(
        "antigravity",
        None,
        SignInStep::OAuthLink {
            auth_url: "https://accounts.example.test/o".to_owned(),
            instructions: "Open the link and sign in.".to_owned(),
            placeholder: "Paste the code".to_owned(),
        },
    );
    let page = render(vec![source], AccountsUi::default());
    assert!(page.contains("https://accounts.example.test/o"));
    assert!(page.contains("Copy sign-in link"));
    assert!(page.contains("dyna_accounts.att-1.input"));
    assert!(page.contains("\"Finish\""));
    assert!(!page.contains("dyna_accounts.att-1.label"));
}

#[test]
fn an_api_key_panel_masks_the_key_takes_a_label_and_shows_its_error() {
    let mut source = pool(Vec::new());
    source.pending_signin = pending("opencode-go", None, api_key_step());
    let ui = AccountsUi {
        error: Some("OpenCode Go didn't accept that key".to_owned()),
        ..AccountsUi::default()
    };
    let page = render(vec![source], ui);
    assert!(page.contains("\"masked\":true"));
    assert!(page.contains("dyna_accounts.att-1.label"));
    assert!(page.contains("Optional label"));
    assert!(page.contains("\"Add\""));
    let panel = page.find("dyna_accounts.att-1.input").unwrap();
    let error = page.find("didn't accept that key").unwrap();
    assert!(panel < error);
    assert!(!page.contains("API KEYS"));
    assert_eq!(page.matches("didn't accept that key").count(), 1);
}

#[test]
fn replacing_a_key_has_no_label_field() {
    let rows = vec![item(
        "k",
        "opencode-go",
        AccountState::Quarantined,
        &[AccountAction::Reconnect],
    )];
    let mut source = pool(rows);
    source.pending_signin = pending("opencode-go", Some("k"), api_key_step());
    let page = render(vec![source], AccountsUi::default());
    assert!(page.contains("dyna_accounts.att-1.input"));
    assert!(!page.contains("dyna_accounts.att-1.label"));
    assert!(page.contains("\"Replace key\""));
}

#[test]
fn a_browser_poll_panel_has_the_link_a_label_and_no_paste_box() {
    let mut source = cli(Vec::new());
    source.pending_signin = pending(
        "mistral-vibe",
        None,
        SignInStep::BrowserPoll {
            auth_url: "https://auth.example.test/vibe".to_owned(),
            instructions: "Sign in in your browser.".to_owned(),
        },
    );
    let page = render(vec![source], AccountsUi::default());
    assert!(page.contains("https://auth.example.test/vibe"));
    assert!(page.contains("I've signed in"));
    assert!(page.contains("dyna_accounts.att-1.label"));
    assert!(!page.contains("dyna_accounts.att-1.input"));
    assert!(page.contains("\"id\":\"signin-cancel\""));
}

#[test]
fn an_installing_panel_shows_title_and_status_without_duplicate_cancel() {
    let mut source = cli(Vec::new());
    source.pending_signin = pending(
        "antigravity",
        None,
        SignInStep::Installing {
            title: "Installing Antigravity CLI…".to_owned(),
            status: "Downloading binary…".to_owned(),
            error: None,
        },
    );
    let page = render(vec![source], AccountsUi::default());
    assert!(page.contains("Installing Antigravity CLI…"));
    assert!(page.contains("Downloading binary…"));
    assert!(page.contains("\"type\":\"status_dot\""));
    assert!(!page.contains("\"id\":\"signin-cancel\""));
    assert!(!page.contains("\"id\":\"signin-retry\""));
    assert!(!page.contains("\"tone\":\"danger\""));
}

#[test]
fn a_failed_install_panel_shows_failed_heading_danger_error_and_try_again() {
    let mut source = cli(Vec::new());
    source.pending_signin = pending(
        "mistral-vibe",
        None,
        SignInStep::Installing {
            title: "Couldn't install Mistral Vibe CLI".to_owned(),
            status: "Starting installer…".to_owned(),
            error: Some("curl failed with exit code 22".to_owned()),
        },
    );
    let page = render(vec![source], AccountsUi::default());
    assert!(page.contains("Couldn't install Mistral Vibe CLI"));
    assert!(page.contains("curl failed with exit code 22"));
    assert!(page.contains("\"tone\":\"danger\""));
    assert!(page.contains("\"id\":\"signin-retry\""));
    assert!(page.contains("\"Try again\""));
    assert!(page.contains("\"provider_id\":\"mistral-vibe\""));
    assert!(!page.contains("\"id\":\"signin-cancel\""));
    assert!(!page.contains("\"type\":\"status_dot\""));
}

#[test]
fn an_error_with_no_panel_open_shows_under_available() {
    let ui = AccountsUi {
        error: Some("Could not start sign-in: down".to_owned()),
        ..AccountsUi::default()
    };
    let page = render(vec![pool(Vec::new())], ui);
    let available = page.find("AVAILABLE").unwrap();
    let error = page.find("Could not start sign-in").unwrap();
    assert!(available < error);
}

#[test]
fn the_home_card_with_no_accounts_links_to_the_page_and_has_no_sign_in() {
    let card = serde_json::to_string(&home_card::surface(&[], 1_000)).unwrap();
    assert!(card.contains("Add account"));
    assert!(card.contains("set_settings_tab"));
    assert!(card.contains("\"tab\":\"accounts\""));
    assert!(!card.contains(accounts::ACTION_SIGNIN_START));
    assert!(!card.contains("dyna_accounts."));
}

#[test]
fn the_home_card_empty_state_is_one_row_with_the_button_at_its_end() {
    let card = serde_json::to_string(&home_card::surface(&[], 1_000)).unwrap();
    let text = card.find("No model accounts yet").unwrap();
    let button = card.find("Add account").unwrap();
    assert!(text < button);
    assert!(card.contains("\"variant\":\"secondary\""));
    assert!(!card.contains("\"type\":\"card\""));
}
