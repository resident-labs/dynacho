use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::ui::{
    BorderSide, NodeStyle, RegisterUiProviderReq, SurfaceBg, UiActionReq, UiActionRes, UiNode,
    UiRenderReq, UiSlot, UiSurface, UiTone,
};
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

use crate::quota::{BalanceState, QuotaReading, QuotaWindow, RouteRequest, now_unix_secs};
use crate::refresh::RefreshMode;
use crate::store::{
    AccountRecord, AccountState, NewAccount, QuarantineRequest, SecretString, TokenGrant, Vendor,
};
use crate::ui::{
    AccountsUi, ActiveSignInView, HEADER_EXTRA_SLOT, RIGHT_DRAWER_SLOT, UI_HEADER_SURFACE_ID,
    UI_SURFACE_ID,
};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError,
};
use crate::{DynaModelPoolPlugin, PLUGIN_ID, SERVICE_NAME};

struct MockUiAdapter {
    vendor: Vendor,
    identity: String,
    access_token: String,
    refresh_token: String,
}

impl MockUiAdapter {
    fn new(vendor: Vendor, identity: &str) -> Self {
        Self {
            vendor,
            identity: identity.to_owned(),
            access_token: "sk-ant-oat01-top-secret-access".to_owned(),
            refresh_token: "sk-ant-ort01-top-secret-refresh".to_owned(),
        }
    }
}

impl VendorAdapter for MockUiAdapter {
    fn vendor_id(&self) -> Vendor {
        self.vendor
    }

    fn complete<'a>(
        &'a self,
        _account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("complete")) })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async { Err(VendorError::Network("temporary".to_owned())) })
    }

    fn fetch_usage<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async {
            Ok(QuotaReading {
                observed_at: 2_000,
                windows: vec![QuotaWindow {
                    model: None,
                    window_secs: 18_000,
                    used_percent: 42.0,
                    reset_at: Some(9_000),
                }],
                balance: BalanceState::Subscription,
            })
        })
    }

    fn start_oauth<'a>(
        &'a self,
        req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async move {
            Ok(StartOAuthRes {
                auth_url: format!(
                    "https://auth.example.test/authorize?state={}&redirect={}",
                    req.state, req.redirect_uri
                ),
                pkce_verifier: SecretString::new("pkce-verifier-top-secret"),
                state: req.state,
            })
        })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        let identity = self.identity.clone();
        let access = self.access_token.clone();
        let refresh = self.refresh_token.clone();
        Box::pin(async move {
            Ok(ExchangeOAuthRes {
                identity: identity.clone(),
                label: identity,
                grant: TokenGrant {
                    access_token: SecretString::new(access),
                    refresh_token: SecretString::new(refresh),
                    expires_at: 9_000_000_000,
                },
                vendor_meta_json: "{}".to_owned(),
            })
        })
    }
}

fn action_req(action_id: &str, payload: serde_json::Value) -> UiActionReq {
    UiActionReq {
        surface_id: UI_SURFACE_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    }
}

async fn run_ui_action(
    plugin: &DynaModelPoolPlugin,
    action_id: &str,
    payload: serde_json::Value,
) -> UiActionRes {
    plugin
        .invoke_service_from(
            Some("nacho.ui.registry"),
            SERVICE_NAME,
            "ui_action",
            Payload::json(&action_req(action_id, payload)).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn ui_render_redacts_secrets_and_actions_manage_accounts() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    plugin
        .register_vendor(Arc::new(MockUiAdapter::new(Vendor::Claude, "aria@example.com")))
        .unwrap();

    let denied = plugin
        .invoke_service_from(Some("evil.plugin"), SERVICE_NAME, "render", Payload::empty())
        .await
        .unwrap_err();
    assert!(matches!(denied, KernelError::Plugin { code, .. } if code == "forbidden"));

    assert!(
        run_ui_action(
            &plugin,
            "start_sign_in",
            json!({ "vendor": "claude", "account_label": "Claude Primary" }),
        )
        .await
        .ok
    );
    let finish = run_ui_action(
        &plugin,
        "submit_callback",
        json!({ "oauth_callback_input": "code_xyz" }),
    )
    .await;
    assert!(finish.ok);
    let acc_id = finish.data["account_id"].as_str().unwrap().to_owned();

    assert!(
        run_ui_action(&plugin, "set_preferred", json!({ "vendor": "claude", "account_id": acc_id }))
            .await
            .ok
    );
    assert_eq!(
        plugin.store().get_preference(Vendor::Claude).unwrap().as_deref(),
        Some(acc_id.as_str())
    );

    let surface_payload = plugin
        .invoke_service_from(Some("nacho.ui.registry"), SERVICE_NAME, "render", Payload::empty())
        .await
        .unwrap();
    let rendered = String::from_utf8(surface_payload.body.clone()).unwrap();
    assert!(rendered.contains("Claude Primary"));
    assert!(rendered.contains("Preferred"));
    assert!(!rendered.contains("sk-ant-oat01-top-secret-access"));
    assert!(!rendered.contains("sk-ant-ort01-top-secret-refresh"));
    assert!(!rendered.contains("pkce-verifier-top-secret"));
    let surface: UiSurface = surface_payload.parse_json().unwrap();
    assert_eq!(surface.id, UI_SURFACE_ID);

    assert!(run_ui_action(&plugin, "confirm_remove", json!({ "account_id": acc_id })).await.ok);
    assert!(plugin.store().get_account(&acc_id).unwrap().is_none());
}

#[tokio::test]
async fn ui_reconnect_clears_cooldown_and_refresh_backoff() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let adapter = Arc::new(MockUiAdapter::new(Vendor::Claude, "aria@example.com"));
    plugin.register_vendor(Arc::clone(&adapter) as Arc<dyn VendorAdapter>).unwrap();

    assert!(
        run_ui_action(&plugin, "start_sign_in", json!({ "vendor": "claude", "account_label": "Claude 1" }))
            .await
            .ok
    );
    let done = run_ui_action(&plugin, "submit_callback", json!({ "oauth_callback_input": "c1" })).await;
    let acc_id = done.data["account_id"].as_str().unwrap().to_owned();

    plugin
        .quota()
        .record_cooldown(&acc_id, None, Duration::from_secs(600), "rate_limit")
        .unwrap();
    assert!(
        plugin
            .refresh()
            .refresh_account(&acc_id, adapter.as_ref(), RefreshMode::Force, 2_000)
            .await
            .is_err()
    );
    assert!(plugin.refresh().backoff_state(&acc_id).unwrap().is_some());

    assert!(
        run_ui_action(&plugin, "start_reconnect", json!({ "vendor": "claude", "account_id": acc_id }))
            .await
            .ok
    );
    assert!(run_ui_action(&plugin, "submit_callback", json!({ "oauth_callback_input": "c2" })).await.ok);
    assert!(plugin.refresh().backoff_state(&acc_id).unwrap().is_none());
    let req = RouteRequest {
        vendor: Vendor::Claude,
        model: "claude-sonnet-4".to_owned(),
        session_id: None,
    };
    let sel = plugin
        .quota()
        .select_account(&req, &HashSet::new(), now_unix_secs())
        .unwrap();
    assert_eq!(sel.account.id, acc_id);
}

#[test]
fn ui_active_attempt_guards_ignore_stale_id() {
    let ui = AccountsUi::new();
    ui.set_active_attempt(Some(ActiveSignInView {
        attempt_id: "attempt_new".to_owned(),
        vendor: Vendor::Claude,
        auth_url: "https://auth.example.test".to_owned(),
        reconnect_account_id: None,
        status_text: "Waiting".to_owned(),
        error_text: None,
    }))
    .unwrap();
    assert!(!ui.set_active_attempt_error_if("attempt_old", "boom".to_owned()).unwrap());
    assert!(!ui.clear_active_attempt_if("attempt_old").unwrap());
    assert!(ui.active_attempt().unwrap().unwrap().error_text.is_none());
    assert!(ui.set_active_attempt_error_if("attempt_new", "boom".to_owned()).unwrap());
    assert_eq!(ui.active_attempt().unwrap().unwrap().error_text.as_deref(), Some("boom"));
    assert!(ui.clear_active_attempt_if("attempt_new").unwrap());
    assert!(ui.active_attempt().unwrap().is_none());
}

async fn render_slot(plugin: &DynaModelPoolPlugin, slot: Option<UiSlot>) -> UiSurface {
    plugin
        .invoke_service_from(
            Some("nacho.ui-registry"),
            SERVICE_NAME,
            "render_ui",
            Payload::json(&UiRenderReq { slot }).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn header_extra_render_reflects_drawer_and_sign_in_state() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let slot = Some(UiSlot::Named {
        name: HEADER_EXTRA_SLOT.to_owned(),
    });

    let initial = render_slot(&plugin, slot.clone()).await;
    assert_eq!(initial.id, UI_HEADER_SURFACE_ID);
    assert_eq!(initial.slot, UiSlot::Named { name: HEADER_EXTRA_SLOT.to_owned() });
    assert!(matches!(
        initial.root,
        UiNode::Button { ref label, ref action_id, tone: UiTone::Default, .. }
            if label == "Accounts" && action_id == "toggle_drawer"
    ));

    let acc = plugin
        .store()
        .stage_account(
            NewAccount {
                id: "acc_exp".to_owned(),
                vendor: Vendor::Claude,
                label: "Expired".to_owned(),
                identity: "exp@example.com".to_owned(),
                grant: TokenGrant {
                    access_token: SecretString::new("a"),
                    refresh_token: SecretString::new("r"),
                    expires_at: 100,
                },
                vendor_meta_json: "{}".to_owned(),
            },
            100,
        )
        .unwrap();
    plugin.store().activate_account(&acc.id, 101).unwrap();
    plugin
        .store()
        .quarantine_account(QuarantineRequest {
            id: acc.id,
            expected_epoch: 1,
            state: AccountState::SignInExpired,
            reason: "expired".to_owned(),
            now: 102,
        })
        .unwrap();

    let expired = render_slot(&plugin, slot.clone()).await;
    assert!(matches!(expired.root, UiNode::Button { tone: UiTone::Danger, .. }));

    assert!(run_ui_action(&plugin, "toggle_drawer", json!({})).await.ok);
    let open = render_slot(&plugin, slot).await;
    assert!(matches!(open.root, UiNode::Button { tone: UiTone::Accent, .. }));
}

#[tokio::test]
async fn right_drawer_closed_and_open_via_toggle_drawer() {
    let plugin = DynaModelPoolPlugin::in_memory().unwrap();
    let slot = Some(UiSlot::Named {
        name: RIGHT_DRAWER_SLOT.to_owned(),
    });

    let closed = render_slot(&plugin, slot.clone()).await;
    assert_eq!(closed.id, UI_SURFACE_ID);
    assert_eq!(
        closed.root,
        UiNode::Box {
            style: NodeStyle::default(),
            children: Vec::new(),
        }
    );

    let toggled = run_ui_action(&plugin, "toggle_drawer", json!({})).await;
    assert!(toggled.ok);
    assert_eq!(toggled.data["open"], json!(true));
    assert!(plugin.ui().is_drawer_open().unwrap());

    let open = render_slot(&plugin, slot.clone()).await;
    let serialized = serde_json::to_string(&open).unwrap();
    assert!(serialized.contains("Close"));
    assert!(serialized.contains("toggle_drawer"));
    match open.root {
        UiNode::Box { style, children } => {
            assert_eq!(style.max_width, Some(680));
            assert_eq!(style.bg, Some(SurfaceBg::Panel));
            assert_eq!(style.border, Some(BorderSide::All));
            assert_eq!(style.radius, Some(12));
            assert_eq!(style.padding_x, Some(16));
            assert_eq!(style.padding_y, Some(16));
            assert_eq!(children.len(), 1);
        }
        other => panic!("expected drawer Box, got {other:?}"),
    }

    assert!(run_ui_action(&plugin, "close_drawer", json!({})).await.ok);
    assert!(!plugin.ui().is_drawer_open().unwrap());
    assert!(run_ui_action(&plugin, "open_drawer", json!({})).await.ok);
    assert!(plugin.ui().is_drawer_open().unwrap());
    let closed_again = run_ui_action(&plugin, "toggle_drawer", json!({})).await;
    assert_eq!(closed_again.data["open"], json!(false));
    let final_surface = render_slot(&plugin, slot).await;
    assert_eq!(
        final_surface.root,
        UiNode::Box {
            style: NodeStyle::default(),
            children: Vec::new(),
        }
    );
}

struct MockUiRegistry {
    providers: Arc<Mutex<Vec<RegisterUiProviderReq>>>,
    events: Arc<Mutex<Vec<String>>>,
}

impl PluginInstance for MockUiRegistry {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.ui-registry".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::UI.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::UI)?;
            let _ = ctx.subscribe(topics::UI_UPDATED)?;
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
            if method == "register_provider" {
                let req: RegisterUiProviderReq = input.parse_json()?;
                self.providers.lock().unwrap().push(req);
            }
            Ok(Payload::empty())
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        _data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        let topic = topic.to_owned();
        Box::pin(async move {
            self.events.lock().unwrap().push(topic);
            Ok(())
        })
    }
}

#[tokio::test]
async fn mount_registers_shell_ui_providers_and_emits_ui_updated() {
    let providers = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let kernel = Kernel::new();
    kernel
        .register_plugin(
            Arc::new(MockUiRegistry {
                providers: Arc::clone(&providers),
                events: Arc::clone(&events),
            }),
            Payload::empty(),
        )
        .await
        .unwrap();
    let pool = Arc::new(DynaModelPoolPlugin::in_memory().unwrap());
    kernel
        .register_plugin(Arc::clone(&pool) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();

    let registered = providers.lock().unwrap().clone();
    assert_eq!(registered.len(), 2);
    assert_eq!(registered[0].id, UI_HEADER_SURFACE_ID);
    assert_eq!(
        registered[0].slot,
        UiSlot::Named { name: HEADER_EXTRA_SLOT.to_owned() }
    );
    assert_eq!(registered[0].priority, 40);
    assert_eq!(registered[1].id, UI_SURFACE_ID);
    assert_eq!(
        registered[1].slot,
        UiSlot::Named { name: RIGHT_DRAWER_SLOT.to_owned() }
    );
    assert_eq!(registered[1].priority, 40);

    assert!(run_ui_action(&pool, "toggle_drawer", json!({})).await.ok);
    assert!(events.lock().unwrap().iter().any(|t| t == topics::UI_UPDATED));

    let headless = Kernel::new();
    headless
        .register_plugin(
            Arc::new(DynaModelPoolPlugin::in_memory().unwrap()),
            Payload::empty(),
        )
        .await
        .unwrap();
}
