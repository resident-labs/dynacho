use crate::accounts::{self, AccountsView};
use crate::home_card;
use crate::store::{AccountState, AccountSummary, Vendor};

fn summary(label: &str, state: AccountState, reason: Option<&str>) -> AccountSummary {
    AccountSummary {
        id: format!("id-{label}"),
        vendor: Vendor::Claude,
        label: label.to_owned(),
        identity: "aria@example.com".to_owned(),
        state,
        registration_epoch: 1,
        expires_at: 0,
        quarantine_reason: reason.map(str::to_owned),
        updated_at: 0,
    }
}

fn page(accounts: Vec<AccountSummary>) -> String {
    let view = AccountsView { accounts, signin: Default::default() };
    serde_json::to_string(&accounts::surface(&view)).unwrap()
}

#[test]
fn the_page_lists_each_account_with_its_state_and_a_reason_when_it_needs_one() {
    let page = page(vec![
        summary("Claude 1", AccountState::Active, None),
        summary("Claude 2", AccountState::SignInExpired, None),
        summary("Claude 3", AccountState::Quarantined, Some("rate limited")),
    ]);
    assert!(page.contains("CONNECTED · 3"));
    assert!(page.contains("Claude 1"));
    assert!(page.contains("aria@example.com"));
    assert!(page.contains("Sign-in expired — reconnect"));
    assert!(page.contains("rate limited"));
    assert!(page.contains("AVAILABLE"));
}

#[test]
fn the_page_without_accounts_has_no_connected_group() {
    let page = page(Vec::new());
    assert!(!page.contains("CONNECTED"));
    assert!(page.contains("AVAILABLE"));
}

#[test]
fn the_home_card_with_no_accounts_links_to_the_page_and_has_no_sign_in() {
    let card = serde_json::to_string(&home_card::surface(&[], 1_000)).unwrap();
    assert!(card.contains("Add an account"));
    assert!(card.contains("set_settings_tab"));
    assert!(card.contains("\"tab\":\"accounts\""));
    assert!(!card.contains("model_pool.signin_start"));
    assert!(!card.contains("dyna_pool_callback"));
}

#[test]
fn an_expired_or_paused_account_can_be_reconnected_and_a_healthy_one_cannot() {
    let page = page(vec![
        summary("Claude 1", AccountState::Active, None),
        summary("Claude 2", AccountState::SignInExpired, None),
        summary("Claude 3", AccountState::Quarantined, Some("rate limited")),
    ]);
    assert!(page.contains("\"reconnect_account_id\":\"id-Claude 2\""));
    assert!(page.contains("\"reconnect_account_id\":\"id-Claude 3\""));
    assert!(!page.contains("\"reconnect_account_id\":\"id-Claude 1\""));
}

#[test]
fn the_home_card_puts_the_add_account_link_on_the_text_row() {
    let card = serde_json::to_string(&home_card::surface(&[], 1_000)).unwrap();
    let text = card.find("No model accounts yet").unwrap();
    let spacer = card.find("\"spacer\"").unwrap();
    let link = card.find("Add an account").unwrap();
    assert!(text < spacer && spacer < link);
}
