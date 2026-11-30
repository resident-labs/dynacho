use std::sync::{Arc, RwLock};

use nacho_contracts::ui::{
    BorderSide, ButtonVariant, NodeStyle, RegisterUiProviderReq, SurfaceBg, TextSize, UiActionReq,
    UiActionRes, UiNode, UiSlot, UiSurface, UiTone,
};
use nacho_contracts::{services, topics};
use nacho_kernel::{Context, KernelError, Payload};
use serde_json::{Value, json};

use crate::oauth::{
    DEFAULT_OAUTH_EXPIRY_SECS, OAuthError, OAuthManager, StartSignInReq, SubmitCallbackReq,
    await_loopback_via_ctx, cancel_loopback_via_ctx, open_url_via_ctx, start_loopback_via_ctx,
};
use crate::quota::{QuotaReading, QuotaRouter, now_unix_secs};
use crate::refresh::RefreshManager;
use crate::store::{AccountRecord, AccountState, PoolStore, Vendor};
use crate::vendor::VendorAdapter;
use crate::{PLUGIN_ID, SERVICE_NAME};

pub const UI_HEADER_SURFACE_ID: &str = "dyna.model-pool.header";
pub const UI_SURFACE_ID: &str = "dyna.model-pool.accounts";
pub const HEADER_EXTRA_SLOT: &str = "header_extra";
pub const RIGHT_DRAWER_SLOT: &str = "status_bar";
const UI_PROVIDER_PRIORITY: i32 = 40;
const LOW_USAGE_THRESHOLD: f64 = 85.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DrawerState {
    #[default]
    Closed,
    Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccountFilter {
    #[default]
    All,
    NeedsSignIn,
    LowUsage,
}

impl AccountFilter {
    fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "all" => Some(Self::All),
            "needs_sign_in" => Some(Self::NeedsSignIn),
            "low_usage" => Some(Self::LowUsage),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActiveSignInView {
    pub attempt_id: String,
    pub vendor: Vendor,
    pub auth_url: String,
    pub reconnect_account_id: Option<String>,
    pub status_text: String,
    pub error_text: Option<String>,
}

#[derive(Debug, Clone)]
struct UiState {
    filter: AccountFilter,
    selected_vendor: Vendor,
    pending_remove_id: Option<String>,
    active_attempt: Option<ActiveSignInView>,
    status_banner: Option<String>,
    drawer: DrawerState,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            filter: AccountFilter::All,
            selected_vendor: Vendor::Claude,
            pending_remove_id: None,
            active_attempt: None,
            status_banner: None,
            drawer: DrawerState::Closed,
        }
    }
}

#[derive(Default)]
pub struct AccountsUi {
    state: RwLock<UiState>,
}

impl AccountsUi {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn render_surface(
        &self,
        store: &PoolStore,
        quota: &QuotaRouter,
        now_secs: i64,
        slot: Option<UiSlot>,
    ) -> Result<UiSurface, KernelError> {
        let snap = self
            .state
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?
            .clone();
        match &slot {
            Some(UiSlot::Named { name }) if name == HEADER_EXTRA_SLOT => {
                let accounts = store
                    .list_accounts(None)
                    .map_err(|e| KernelError::plugin("store_error", e.to_string()))?;
                Ok(render_header_surface(&snap, &accounts))
            }
            Some(UiSlot::Named { name }) if name == RIGHT_DRAWER_SLOT => {
                if snap.drawer == DrawerState::Closed {
                    return Ok(render_closed_drawer_surface());
                }
                let panel = render_accounts_panel(&snap, store, quota, now_secs, true)?;
                Ok(render_open_drawer_surface(panel))
            }
            _ => {
                let panel = render_accounts_panel(&snap, store, quota, now_secs, false)?;
                Ok(UiSurface {
                    id: UI_SURFACE_ID.to_owned(),
                    plugin_id: PLUGIN_ID.to_owned(),
                    service: SERVICE_NAME.to_owned(),
                    slot: slot.unwrap_or_else(|| UiSlot::Named {
                        name: RIGHT_DRAWER_SLOT.to_owned(),
                    }),
                    priority: UI_PROVIDER_PRIORITY,
                    root: panel,
                })
            }
        }
    }

    pub fn toggle_drawer(&self) -> Result<bool, KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        guard.drawer = match guard.drawer {
            DrawerState::Closed => DrawerState::Open,
            DrawerState::Open => DrawerState::Closed,
        };
        Ok(guard.drawer == DrawerState::Open)
    }

    pub fn set_drawer_open(&self, open: bool) -> Result<(), KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        guard.drawer = if open {
            DrawerState::Open
        } else {
            DrawerState::Closed
        };
        Ok(())
    }

    pub fn is_drawer_open(&self) -> Result<bool, KernelError> {
        let guard = self
            .state
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        Ok(guard.drawer == DrawerState::Open)
    }

    pub fn set_filter(&self, filter: AccountFilter) -> Result<(), KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        guard.filter = filter;
        Ok(())
    }

    pub fn set_selected_vendor(&self, vendor: Vendor) -> Result<(), KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        guard.selected_vendor = vendor;
        Ok(())
    }

    pub fn set_pending_remove(&self, account_id: Option<String>) -> Result<(), KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        guard.pending_remove_id = account_id;
        Ok(())
    }

    pub fn set_banner(&self, text: Option<String>) -> Result<(), KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        guard.status_banner = text;
        Ok(())
    }

    pub fn set_active_attempt(&self, attempt: Option<ActiveSignInView>) -> Result<(), KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        guard.active_attempt = attempt;
        Ok(())
    }

    pub(crate) fn clear_active_attempt_if(&self, attempt_id: &str) -> Result<bool, KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        if guard
            .active_attempt
            .as_ref()
            .is_some_and(|a| a.attempt_id == attempt_id)
        {
            guard.active_attempt = None;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn set_active_attempt_error_if(
        &self,
        attempt_id: &str,
        error_text: String,
    ) -> Result<bool, KernelError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        if let Some(active) = guard.active_attempt.as_mut()
            && active.attempt_id == attempt_id
        {
            active.error_text = Some(error_text);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn active_attempt(&self) -> Result<Option<ActiveSignInView>, KernelError> {
        let guard = self
            .state
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        Ok(guard.active_attempt.clone())
    }

    pub fn selected_vendor(&self) -> Result<Vendor, KernelError> {
        let guard = self
            .state
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "ui state lock poisoned"))?;
        Ok(guard.selected_vendor)
    }
}

pub async fn register_ui_provider(ctx: &Context) {
    let providers = [
        RegisterUiProviderReq {
            id: UI_HEADER_SURFACE_ID.to_owned(),
            plugin_id: PLUGIN_ID.to_owned(),
            service: SERVICE_NAME.to_owned(),
            slot: UiSlot::Named {
                name: HEADER_EXTRA_SLOT.to_owned(),
            },
            priority: UI_PROVIDER_PRIORITY,
        },
        RegisterUiProviderReq {
            id: UI_SURFACE_ID.to_owned(),
            plugin_id: PLUGIN_ID.to_owned(),
            service: SERVICE_NAME.to_owned(),
            slot: UiSlot::Named {
                name: RIGHT_DRAWER_SLOT.to_owned(),
            },
            priority: UI_PROVIDER_PRIORITY,
        },
    ];
    for req in providers {
        if let Ok(payload) = Payload::json(&req) {
            let _ = ctx
                .call_service(services::UI, "register_provider", payload)
                .await;
        }
    }
}

pub struct UiActionContext<'a> {
    pub ui: &'a Arc<AccountsUi>,
    pub store: &'a Arc<PoolStore>,
    pub quota: &'a Arc<QuotaRouter>,
    pub refresh: &'a Arc<RefreshManager>,
    pub oauth: &'a Arc<OAuthManager>,
    pub kernel_ctx: Option<&'a Context>,
}

pub async fn handle_ui_action(
    ctx: &UiActionContext<'_>,
    req: UiActionReq,
    resolve_adapter: impl Fn(Vendor) -> Result<Arc<dyn VendorAdapter>, KernelError>,
) -> Result<UiActionRes, KernelError> {
    let action_id = req.action_id.clone();
    let res = match action_id.as_str() {
        "toggle_drawer" => {
            let open = ctx.ui.toggle_drawer()?;
            Ok(action_ok("Drawer toggled", json!({ "open": open })))
        }
        "open_drawer" => {
            ctx.ui.set_drawer_open(true)?;
            Ok(action_ok("Drawer opened", json!({ "open": true })))
        }
        "close_drawer" => {
            ctx.ui.set_drawer_open(false)?;
            Ok(action_ok("Drawer closed", json!({ "open": false })))
        }
        "set_filter" => handle_set_filter(ctx.ui, &req.payload),
        "select_vendor" => handle_select_vendor(ctx.ui, &req.payload),
        "set_preferred" => handle_set_preferred(ctx, &req.payload),
        "clear_preferred" => handle_clear_preferred(ctx, &req.payload),
        "request_remove" => handle_request_remove(ctx.ui, &req.payload),
        "cancel_remove" => {
            ctx.ui.set_pending_remove(None)?;
            Ok(action_ok("Removal cancelled", Value::Null))
        }
        "confirm_remove" => handle_confirm_remove(ctx, &req.payload),
        "refresh_usage" => handle_refresh_usage(ctx, &req.payload, &resolve_adapter).await,
        "start_sign_in" => handle_start_sign_in(ctx, &req.payload, false, &resolve_adapter).await,
        "start_reconnect" => handle_start_sign_in(ctx, &req.payload, true, &resolve_adapter).await,
        "submit_callback" => handle_submit_callback(ctx, &req.payload, &resolve_adapter).await,
        "cancel_sign_in" => handle_cancel_sign_in(ctx).await,
        "open_auth_url" => handle_open_auth_url(ctx).await,
        other => Ok(action_err(format!("Unknown action '{other}'"))),
    }?;
    if res.ok
        && let Some(kctx) = ctx.kernel_ctx
    {
        emit_ui_updated(kctx, &action_id).await;
    }
    Ok(res)
}

async fn emit_ui_updated(ctx: &Context, action_id: &str) {
    if let Ok(payload) = Payload::json(&json!({
        "kind": "action",
        "plugin_id": PLUGIN_ID,
        "action_id": action_id,
    })) {
        let _ = ctx.emit(topics::UI_UPDATED, payload).await;
    }
}

fn handle_set_filter(ui: &AccountsUi, payload: &Value) -> Result<UiActionRes, KernelError> {
    let raw = payload.get("filter").and_then(Value::as_str).unwrap_or("all");
    let Some(filter) = AccountFilter::from_str(raw) else {
        return Ok(action_err("Invalid filter"));
    };
    ui.set_filter(filter)?;
    Ok(action_ok("Filter updated", json!({ "filter": raw })))
}

fn handle_select_vendor(ui: &AccountsUi, payload: &Value) -> Result<UiActionRes, KernelError> {
    let raw = payload.get("vendor").and_then(Value::as_str).unwrap_or("");
    let Ok(vendor) = Vendor::parse(raw) else {
        return Ok(action_err("Invalid vendor"));
    };
    ui.set_selected_vendor(vendor)?;
    Ok(action_ok("Vendor selected", json!({ "vendor": vendor.as_str() })))
}

fn handle_set_preferred(
    ctx: &UiActionContext<'_>,
    payload: &Value,
) -> Result<UiActionRes, KernelError> {
    let vendor_raw = payload.get("vendor").and_then(Value::as_str).unwrap_or("");
    let account_id = payload
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(vendor) = Vendor::parse(vendor_raw) else {
        return Ok(action_err("Invalid vendor"));
    };
    if let Err(err) = ctx.store.set_preference(vendor, account_id, now_unix_secs()) {
        return Ok(action_err(err.to_string()));
    }
    ctx.ui.set_banner(Some("Preferred account updated".to_owned()))?;
    Ok(action_ok(
        "Preferred account updated",
        json!({ "vendor": vendor.as_str(), "account_id": account_id }),
    ))
}

fn handle_clear_preferred(
    ctx: &UiActionContext<'_>,
    payload: &Value,
) -> Result<UiActionRes, KernelError> {
    let vendor_raw = payload.get("vendor").and_then(Value::as_str).unwrap_or("");
    let Ok(vendor) = Vendor::parse(vendor_raw) else {
        return Ok(action_err("Invalid vendor"));
    };
    if let Err(err) = ctx.store.clear_preference(vendor) {
        return Ok(action_err(err.to_string()));
    }
    ctx.ui.set_banner(Some("Preferred account cleared".to_owned()))?;
    Ok(action_ok("Preferred account cleared", json!({ "vendor": vendor.as_str() })))
}

fn handle_request_remove(ui: &AccountsUi, payload: &Value) -> Result<UiActionRes, KernelError> {
    let account_id = payload
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if account_id.is_empty() {
        return Ok(action_err("Missing account_id"));
    }
    ui.set_pending_remove(Some(account_id.clone()))?;
    Ok(action_ok(
        "Confirm removal to delete credentials",
        json!({ "pending_remove_id": account_id }),
    ))
}

fn handle_confirm_remove(
    ctx: &UiActionContext<'_>,
    payload: &Value,
) -> Result<UiActionRes, KernelError> {
    let account_id = payload
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if account_id.is_empty() {
        return Ok(action_err("Missing account_id"));
    }
    if let Err(err) = ctx.store.delete_account(account_id) {
        return Ok(action_err(err.to_string()));
    }
    let _ = ctx.quota.evict_account(account_id);
    let _ = ctx.refresh.evict_account(account_id);
    ctx.ui.set_pending_remove(None)?;
    ctx.ui.set_banner(Some("Account removed".to_owned()))?;
    Ok(action_ok("Account removed", json!({ "account_id": account_id })))
}

async fn handle_refresh_usage(
    ctx: &UiActionContext<'_>,
    payload: &Value,
    resolve_adapter: &impl Fn(Vendor) -> Result<std::sync::Arc<dyn VendorAdapter>, KernelError>,
) -> Result<UiActionRes, KernelError> {
    let target_id = payload.get("account_id").and_then(Value::as_str);
    let accounts = ctx
        .store
        .list_accounts(None)
        .map_err(|e| KernelError::plugin("store_error", e.to_string()))?;
    let mut refreshed = 0_usize;
    for acc in accounts {
        if acc.state != AccountState::Active {
            continue;
        }
        if let Some(id) = target_id
            && acc.id != id
        {
            continue;
        }
        if let Ok(adapter) = resolve_adapter(acc.vendor)
            && let Ok(reading) = adapter.fetch_usage(&acc).await
        {
            let _ = ctx
                .quota
                .publish_reading(&acc.id, acc.registration_epoch, reading);
            refreshed += 1;
        }
    }
    ctx.ui
        .set_banner(Some(format!("Refreshed usage for {refreshed} account(s)")))?;
    Ok(action_ok("Usage refreshed", json!({ "refreshed": refreshed })))
}

async fn handle_start_sign_in(
    ctx: &UiActionContext<'_>,
    payload: &Value,
    is_reconnect: bool,
    resolve_adapter: &impl Fn(Vendor) -> Result<Arc<dyn VendorAdapter>, KernelError>,
) -> Result<UiActionRes, KernelError> {
    let mut start_req = build_start_sign_in_req(ctx.ui, payload, is_reconnect)?;
    let adapter = resolve_adapter(start_req.vendor)?;
    let mut started_loopback_id = None;
    if let Some(kctx) = ctx.kernel_ctx
        && let Ok(lb) = start_loopback_via_ctx(kctx, None).await
    {
        start_req.redirect_uri = Some(lb.redirect_uri);
        start_req.loopback_callback_id = Some(lb.callback_id.clone());
        started_loopback_id = Some(lb.callback_id);
    }
    let started = match ctx
        .oauth
        .start_sign_in(start_req, adapter.as_ref(), now_unix_secs())
        .await
    {
        Ok(res) => res,
        Err(err) => {
            if let (Some(kctx), Some(cb_id)) = (ctx.kernel_ctx, started_loopback_id) {
                let _ = cancel_loopback_via_ctx(kctx, cb_id).await;
            }
            return Ok(action_err(err.to_string()));
        }
    };
    ctx.ui.set_active_attempt(Some(ActiveSignInView {
        attempt_id: started.attempt_id.clone(),
        vendor: started.vendor,
        auth_url: started.auth_url.clone(),
        reconnect_account_id: started.reconnect_account_id.clone(),
        status_text: "Waiting for callback or pasted code".to_owned(),
        error_text: None,
    }))?;
    if let (Some(kctx), Some(cb_id)) = (ctx.kernel_ctx, started_loopback_id) {
        spawn_loopback_watcher(ctx, kctx.clone(), cb_id, started.attempt_id.clone(), adapter);
    }
    Ok(action_ok(
        "Sign-in started",
        json!({
            "attempt_id": started.attempt_id,
            "vendor": started.vendor.as_str(),
            "auth_url": started.auth_url,
        }),
    ))
}

fn spawn_loopback_watcher(
    ctx: &UiActionContext<'_>,
    kctx: Context,
    callback_id: String,
    attempt_id: String,
    adapter: Arc<dyn VendorAdapter>,
) {
    let ui = Arc::clone(ctx.ui);
    let quota = Arc::clone(ctx.quota);
    let refresh = Arc::clone(ctx.refresh);
    let oauth = Arc::clone(ctx.oauth);
    let timeout_ms = u64::try_from(DEFAULT_OAUTH_EXPIRY_SECS).ok().map(|s| s * 1000);
    tokio::spawn(async move {
        let Ok(res) = await_loopback_via_ctx(&kctx, callback_id, timeout_ms).await else {
            return;
        };
        let Some(code) = res.params.get("code").filter(|c| !c.trim().is_empty()) else {
            return;
        };
        let Some(state) = res.params.get("state").filter(|s| !s.trim().is_empty()) else {
            if ui
                .set_active_attempt_error_if(&attempt_id, OAuthError::StateMismatch.to_string())
                .unwrap_or(false)
            {
                emit_ui_updated(&kctx, "loopback_failed").await;
            }
            return;
        };
        let req = SubmitCallbackReq {
            attempt_id: attempt_id.clone(),
            input: format!("{code}#{state}"),
        };
        match oauth.submit_callback(req, adapter.as_ref(), now_unix_secs()).await {
            Ok(status) => {
                if let Some(account_id) = status.account_id.as_deref() {
                    let _ = quota.clear_cooldowns(account_id);
                    let _ = refresh.reset_backoff(account_id);
                }
                if ui.clear_active_attempt_if(&attempt_id).unwrap_or(false) {
                    let _ = ui.set_banner(Some("Account connected".to_owned()));
                }
                emit_ui_updated(&kctx, "loopback_connected").await;
            }
            Err(err) => {
                if ui
                    .set_active_attempt_error_if(&attempt_id, err.to_string())
                    .unwrap_or(false)
                {
                    emit_ui_updated(&kctx, "loopback_failed").await;
                }
            }
        }
    });
}

fn build_start_sign_in_req(
    ui: &AccountsUi,
    payload: &Value,
    is_reconnect: bool,
) -> Result<StartSignInReq, KernelError> {
    let vendor = payload
        .get("vendor")
        .and_then(Value::as_str)
        .and_then(|v| Vendor::parse(v).ok())
        .unwrap_or(ui.selected_vendor()?);
    let label = payload
        .get("account_label")
        .or_else(|| payload.get("label"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let reconnect_account_id = if is_reconnect {
        payload
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        None
    };
    Ok(StartSignInReq {
        vendor,
        label,
        reconnect_account_id,
        redirect_uri: None,
        loopback_callback_id: None,
    })
}

async fn handle_submit_callback(
    ctx: &UiActionContext<'_>,
    payload: &Value,
    resolve_adapter: &impl Fn(Vendor) -> Result<std::sync::Arc<dyn VendorAdapter>, KernelError>,
) -> Result<UiActionRes, KernelError> {
    let Some(mut active) = ctx.ui.active_attempt()? else {
        return Ok(action_err("No active sign-in attempt"));
    };
    let input = payload
        .get("oauth_callback_input")
        .or_else(|| payload.get("input"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let adapter = resolve_adapter(active.vendor)?;
    match ctx
        .oauth
        .submit_callback(
            SubmitCallbackReq {
                attempt_id: active.attempt_id.clone(),
                input,
            },
            adapter.as_ref(),
            now_unix_secs(),
        )
        .await
    {
        Ok(status) => {
            if let Some(account_id) = status.account_id.as_deref() {
                let _ = ctx.quota.clear_cooldowns(account_id);
                let _ = ctx.refresh.reset_backoff(account_id);
            }
            ctx.ui.set_active_attempt(None)?;
            ctx.ui.set_banner(Some("Account connected".to_owned()))?;
            Ok(action_ok(
                "Account connected",
                json!({ "account_id": status.account_id }),
            ))
        }
        Err(err) => {
            active.error_text = Some(err.to_string());
            ctx.ui.set_active_attempt(Some(active))?;
            Ok(action_err(err.to_string()))
        }
    }
}

async fn handle_cancel_sign_in(ctx: &UiActionContext<'_>) -> Result<UiActionRes, KernelError> {
    if let Some(active) = ctx.ui.active_attempt()? {
        if let Ok(Some(cb_id)) = ctx.oauth.cancel_sign_in(&active.attempt_id)
            && let Some(kctx) = ctx.kernel_ctx
        {
            let _ = cancel_loopback_via_ctx(kctx, cb_id).await;
        }
        ctx.ui.set_active_attempt(None)?;
    }
    Ok(action_ok("Sign-in cancelled", Value::Null))
}

async fn handle_open_auth_url(ctx: &UiActionContext<'_>) -> Result<UiActionRes, KernelError> {
    let Some(active) = ctx.ui.active_attempt()? else {
        return Ok(action_err("No active sign-in attempt"));
    };
    if let Some(kctx) = ctx.kernel_ctx {
        let _ = open_url_via_ctx(kctx, active.auth_url.clone()).await;
    }
    Ok(action_ok("Opened sign-in URL", json!({ "auth_url": active.auth_url })))
}

fn render_header_surface(snap: &UiState, accounts: &[AccountRecord]) -> UiSurface {
    let needs_sign_in = accounts
        .iter()
        .any(|a| a.state == AccountState::SignInExpired || a.state == AccountState::Quarantined);
    let tone = if snap.drawer == DrawerState::Open {
        UiTone::Accent
    } else if needs_sign_in {
        UiTone::Danger
    } else {
        UiTone::Default
    };
    UiSurface {
        id: UI_HEADER_SURFACE_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        slot: UiSlot::Named {
            name: HEADER_EXTRA_SLOT.to_owned(),
        },
        priority: UI_PROVIDER_PRIORITY,
        root: ui_button("Accounts", "toggle_drawer", tone, json!({})),
    }
}

fn render_closed_drawer_surface() -> UiSurface {
    UiSurface {
        id: UI_SURFACE_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        slot: UiSlot::Named {
            name: RIGHT_DRAWER_SLOT.to_owned(),
        },
        priority: UI_PROVIDER_PRIORITY,
        root: UiNode::Box {
            style: NodeStyle::default(),
            children: Vec::new(),
        },
    }
}

fn render_open_drawer_surface(panel: UiNode) -> UiSurface {
    UiSurface {
        id: UI_SURFACE_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        slot: UiSlot::Named {
            name: RIGHT_DRAWER_SLOT.to_owned(),
        },
        priority: UI_PROVIDER_PRIORITY,
        root: UiNode::Box {
            style: NodeStyle {
                max_width: Some(680),
                bg: Some(SurfaceBg::Panel),
                border: Some(BorderSide::All),
                radius: Some(12),
                padding_x: Some(16),
                padding_y: Some(16),
                ..NodeStyle::default()
            },
            children: vec![panel],
        },
    }
}

fn render_accounts_panel(
    snap: &UiState,
    store: &PoolStore,
    quota: &QuotaRouter,
    now_secs: i64,
    show_close: bool,
) -> Result<UiNode, KernelError> {
    let accounts = store
        .list_accounts(None)
        .map_err(|e| KernelError::plugin("store_error", e.to_string()))?;
    let mut children = vec![render_header(snap.filter, show_close), UiNode::Divider];
    if let Some(banner) = &snap.status_banner {
        children.push(UiNode::Text {
            value: banner.clone(),
            tone: UiTone::Accent,
            bold: false,
        });
    }
    for vendor in [Vendor::Claude, Vendor::Codex] {
        let preferred_id = store
            .get_preference(vendor)
            .map_err(|e| KernelError::plugin("store_error", e.to_string()))?;
        let group_ctx = VendorGroupCtx {
            preferred_id: preferred_id.as_deref(),
            snap,
            quota,
            now_secs,
        };
        children.push(render_vendor_group(vendor, &accounts, &group_ctx));
    }
    children.push(UiNode::Divider);
    children.push(render_sign_in_panel(snap));
    Ok(UiNode::Column { gap: 12, children })
}

fn render_header(active_filter: AccountFilter, show_close: bool) -> UiNode {
    let mut children = vec![
        UiNode::Text {
            value: "Model Accounts".to_owned(),
            tone: UiTone::Default,
            bold: true,
        },
        filter_chip("All", "all", active_filter == AccountFilter::All),
        filter_chip(
            "Needs sign-in",
            "needs_sign_in",
            active_filter == AccountFilter::NeedsSignIn,
        ),
        filter_chip(
            "Low usage",
            "low_usage",
            active_filter == AccountFilter::LowUsage,
        ),
        UiNode::Button {
            label: "Refresh usage".to_owned(),
            action_id: "refresh_usage".to_owned(),
            tone: UiTone::Default,
            payload: json!({}),
        },
    ];
    if show_close {
        children.push(ui_button("Close", "toggle_drawer", UiTone::Muted, json!({})));
    }
    UiNode::Row { gap: 8, children }
}

fn filter_chip(label: &str, filter_key: &str, selected: bool) -> UiNode {
    UiNode::Button {
        label: label.to_owned(),
        action_id: "set_filter".to_owned(),
        tone: if selected {
            UiTone::Accent
        } else {
            UiTone::Muted
        },
        payload: json!({ "filter": filter_key }),
    }
}

struct VendorGroupCtx<'a> {
    preferred_id: Option<&'a str>,
    snap: &'a UiState,
    quota: &'a QuotaRouter,
    now_secs: i64,
}

fn render_vendor_group(
    vendor: Vendor,
    accounts: &[AccountRecord],
    ctx: &VendorGroupCtx<'_>,
) -> UiNode {
    let title = vendor_display_name(vendor);
    let mut rows: Vec<(AccountRecord, Option<QuotaReading>)> = accounts
        .iter()
        .filter(|a| a.vendor == vendor)
        .map(|a| {
            let r = ctx
                .quota
                .get_reading(&a.id, a.registration_epoch, ctx.now_secs)
                .ok()
                .flatten();
            (a.clone(), r)
        })
        .filter(|(a, r)| matches_filter(a, r.as_ref(), ctx.snap.filter))
        .collect();
    rows.sort_by(|(a, ra), (b, rb)| {
        account_sort_rank(a, ra.as_ref())
            .cmp(&account_sort_rank(b, rb.as_ref()))
            .then_with(|| a.label.cmp(&b.label))
    });
    let children = if rows.is_empty() {
        vec![UiNode::Text {
            value: format!("No {title} accounts"),
            tone: UiTone::Muted,
            bold: false,
        }]
    } else {
        rows.iter()
            .enumerate()
            .map(|(idx, (acc, reading))| {
                let name = if acc.label.trim().is_empty() {
                    format!("{title} account {}", idx + 1)
                } else {
                    acc.label.clone()
                };
                render_account_card(
                    acc,
                    &name,
                    reading.as_ref(),
                    ctx.preferred_id == Some(acc.id.as_str()),
                    ctx.snap.pending_remove_id.as_deref() == Some(acc.id.as_str()),
                )
            })
            .collect()
    };
    UiNode::Card {
        title: Some(title.to_owned()),
        tone: UiTone::Default,
        children,
    }
}

fn render_account_card(
    acc: &AccountRecord,
    display_name: &str,
    reading: Option<&QuotaReading>,
    is_preferred: bool,
    confirming_remove: bool,
) -> UiNode {
    let (pill_label, pill_tone) = account_status_pill(acc, reading);
    let mut header_nodes = vec![
        UiNode::Text {
            value: display_name.to_owned(),
            tone: UiTone::Default,
            bold: true,
        },
        UiNode::Badge {
            label: pill_label.to_owned(),
            tone: pill_tone,
        },
    ];
    if is_preferred {
        header_nodes.push(UiNode::Badge {
            label: "Preferred".to_owned(),
            tone: UiTone::Accent,
        });
    }
    let mut card_children = vec![UiNode::Row {
        gap: 8,
        children: header_nodes,
    }];
    if acc.state == AccountState::Active
        && let Some(r) = reading
    {
        for win in r.windows.iter().take(3) {
            let pct = win.used_percent.clamp(0.0, 100.0).round() as u32;
            let win_label = if win.window_secs <= 21_600 {
                format!("5h ({pct}%)")
            } else {
                format!("7d ({pct}%)")
            };
            card_children.push(UiNode::Progress {
                value: pct,
                max: 100,
                label: Some(win_label),
            });
        }
    }
    card_children.push(render_account_actions(acc, is_preferred, confirming_remove));
    UiNode::Card {
        title: None,
        tone: UiTone::Default,
        children: card_children,
    }
}

fn ui_button(label: &str, action_id: &str, tone: UiTone, payload: Value) -> UiNode {
    UiNode::Button {
        label: label.to_owned(),
        action_id: action_id.to_owned(),
        tone,
        payload,
    }
}

fn ui_text_input(field_id: &str, placeholder: &str, submit_action: &str) -> UiNode {
    UiNode::TextInput {
        field_id: field_id.to_owned(),
        placeholder: placeholder.to_owned(),
        value: String::new(),
        icon: None,
        shortcut_hint: None,
        masked: false,
        service: SERVICE_NAME.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        submit_action: Some(submit_action.to_owned()),
    }
}

fn ui_primary_action(
    id: &str,
    label: &str,
    action_id: &str,
    payload: Value,
    field_id: &str,
) -> UiNode {
    UiNode::ActionButton {
        id: id.to_owned(),
        label: Some(label.to_owned()),
        icon: None,
        tooltip: None,
        variant: ButtonVariant::Primary,
        service: SERVICE_NAME.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        action_id: action_id.to_owned(),
        payload,
        field_ids: vec![field_id.to_owned()],
        disabled: false,
    }
}

fn render_account_actions(
    acc: &AccountRecord,
    is_preferred: bool,
    confirming_remove: bool,
) -> UiNode {
    let pref_label = if is_preferred { "Clear preferred" } else { "Set preferred" };
    let pref_action = if is_preferred { "clear_preferred" } else { "set_preferred" };
    let mut actions = vec![
        ui_button(
            pref_label,
            pref_action,
            UiTone::Accent,
            json!({ "vendor": acc.vendor.as_str(), "account_id": acc.id }),
        ),
        ui_button(
            "Refresh usage",
            "refresh_usage",
            UiTone::Default,
            json!({ "account_id": acc.id }),
        ),
        ui_button(
            "Reconnect",
            "start_reconnect",
            UiTone::Default,
            json!({ "vendor": acc.vendor.as_str(), "account_id": acc.id }),
        ),
    ];
    if confirming_remove {
        actions.push(ui_button(
            "Confirm remove",
            "confirm_remove",
            UiTone::Danger,
            json!({ "account_id": acc.id }),
        ));
        actions.push(ui_button("Cancel", "cancel_remove", UiTone::Muted, json!({})));
    } else {
        actions.push(ui_button(
            "Remove",
            "request_remove",
            UiTone::Danger,
            json!({ "account_id": acc.id }),
        ));
    }
    UiNode::Row {
        gap: 8,
        children: actions,
    }
}

fn render_sign_in_panel(snap: &UiState) -> UiNode {
    let claude_tone = if snap.selected_vendor == Vendor::Claude {
        UiTone::Accent
    } else {
        UiTone::Muted
    };
    let codex_tone = if snap.selected_vendor == Vendor::Codex {
        UiTone::Accent
    } else {
        UiTone::Muted
    };
    let mut children = vec![
        UiNode::Row {
            gap: 8,
            children: vec![
                ui_button("Claude", "select_vendor", claude_tone, json!({ "vendor": "claude" })),
                ui_button("Codex", "select_vendor", codex_tone, json!({ "vendor": "codex" })),
            ],
        },
        ui_text_input(
            "account_label",
            "Account label (1-128 chars, no @)",
            "start_sign_in",
        ),
        ui_primary_action(
            "start_sign_in_btn",
            "Start sign-in",
            "start_sign_in",
            json!({ "vendor": snap.selected_vendor.as_str() }),
            "account_label",
        ),
    ];
    if let Some(active) = &snap.active_attempt {
        children.extend(render_active_attempt_nodes(active));
    }
    UiNode::Card {
        title: Some("Add or Reconnect Account".to_owned()),
        tone: UiTone::Default,
        children,
    }
}

fn render_active_attempt_nodes(active: &ActiveSignInView) -> Vec<UiNode> {
    let mut nodes = vec![
        UiNode::Text {
            value: active.status_text.clone(),
            tone: UiTone::Accent,
            bold: false,
        },
        UiNode::SelectableText {
            id: "oauth_auth_url".to_owned(),
            value: active.auth_url.clone(),
            size: TextSize::Xs,
            tone: UiTone::Muted,
        },
        ui_text_input(
            "oauth_callback_input",
            "Paste callback URL or authorization code",
            "submit_callback",
        ),
        UiNode::Row {
            gap: 8,
            children: vec![
                ui_button("Open in browser", "open_auth_url", UiTone::Default, json!({})),
                ui_primary_action(
                    "submit_callback_btn",
                    "Finish sign-in",
                    "submit_callback",
                    json!({}),
                    "oauth_callback_input",
                ),
                ui_button("Cancel", "cancel_sign_in", UiTone::Muted, json!({})),
            ],
        },
    ];
    if let Some(err) = &active.error_text {
        nodes.push(UiNode::Text {
            value: err.clone(),
            tone: UiTone::Danger,
            bold: false,
        });
    }
    nodes
}

fn vendor_display_name(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "Claude",
        Vendor::Codex => "Codex",
    }
}

fn is_low_usage(reading: Option<&QuotaReading>) -> bool {
    reading.is_some_and(|r| r.windows.iter().any(|w| w.used_percent >= LOW_USAGE_THRESHOLD))
}

fn matches_filter(
    acc: &AccountRecord,
    reading: Option<&QuotaReading>,
    filter: AccountFilter,
) -> bool {
    match filter {
        AccountFilter::All => true,
        AccountFilter::NeedsSignIn => {
            acc.state == AccountState::SignInExpired || acc.state == AccountState::Quarantined
        }
        AccountFilter::LowUsage => acc.state == AccountState::Active && is_low_usage(reading),
    }
}

fn account_sort_rank(acc: &AccountRecord, reading: Option<&QuotaReading>) -> u8 {
    match acc.state {
        AccountState::SignInExpired => 0,
        AccountState::Quarantined => 1,
        AccountState::Active if is_low_usage(reading) => 2,
        AccountState::Active => 3,
        AccountState::Staged => 4,
    }
}

fn account_status_pill(
    acc: &AccountRecord,
    reading: Option<&QuotaReading>,
) -> (&'static str, UiTone) {
    match acc.state {
        AccountState::SignInExpired => ("Sign-in expired", UiTone::Danger),
        AccountState::Quarantined => ("Quarantined", UiTone::Danger),
        AccountState::Staged => ("Staged", UiTone::Muted),
        AccountState::Active if is_low_usage(reading) => ("Low usage", UiTone::Warning),
        AccountState::Active => ("Active", UiTone::Success),
    }
}

fn action_ok(message: impl Into<String>, data: Value) -> UiActionRes {
    UiActionRes {
        ok: true,
        message: Some(message.into()),
        data,
    }
}

fn action_err(message: impl Into<String>) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message.into()),
        data: Value::Null,
    }
}
