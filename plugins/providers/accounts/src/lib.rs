pub mod context_cell;
pub mod quota;
pub mod registry;
pub mod store;
mod ui;

#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{
    self as contracts, ACCOUNTS_SERVICE, AccountIdReq, AccountSetPreferredReq, AcquireAccountReq,
    ClearSessionAffinityReq, ClearSoftPinReq, ImportAccountsReq, ListAccountProvidersRes,
    ListAccountsReq, ListAccountsRes, ListModelsReq, PublishReadingReq, RegisterProviderReq,
    ReportOutcomeReq, RoutingSnapshotReq, RoutingSnapshotRes, SetAccountStateReq, SetSoftPinReq,
    StartAvailability, StartAvailabilityRequest, UnregisterPluginReq, UpsertAccountReq,
};
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Deserialize;
use serde_json::json;

use crate::context_cell::ContextCell;
use crate::quota::{QuotaError, QuotaRouter, now_unix_ms, now_unix_secs};
use crate::registry::ProviderRegistry;
use crate::store::{AccountStore, StoreError};

pub const PLUGIN_ID: &str = "dyna.accounts";
pub const PLUGIN_VERSION: &str = "0.1.0";
pub const SERVICE_NAME: &str = ACCOUNTS_SERVICE;
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";

#[derive(Debug, Deserialize)]
struct SessionClosedEvent {
    #[serde(default)]
    closed: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PluginDeactivatedEvent {
    plugin_id: String,
}

pub struct DynaAccountsPlugin {
    store: Arc<AccountStore>,
    quota: Arc<QuotaRouter>,
    registry: Arc<ProviderRegistry>,
    ctx: ContextCell,
    accounts_ui: Mutex<ui::AccountsUi>,
}

impl Default for DynaAccountsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl DynaAccountsPlugin {
    pub fn new() -> Self {
        let ctx = ContextCell::new();
        let store = Arc::new(AccountStore::new(ctx.clone()));
        let quota = Arc::new(QuotaRouter::new(Arc::clone(&store)));
        Self {
            store,
            quota,
            registry: Arc::new(ProviderRegistry::new()),
            ctx,
            accounts_ui: Mutex::new(ui::AccountsUi::default()),
        }
    }

    pub fn store(&self) -> &Arc<AccountStore> {
        &self.store
    }

    pub fn quota(&self) -> &Arc<QuotaRouter> {
        &self.quota
    }

    pub fn registry(&self) -> &Arc<ProviderRegistry> {
        &self.registry
    }

    pub(crate) async fn emit_ui_updated(&self, kind: &str) {
        if let Some(ctx) = self.ctx.get()
            && let Ok(payload) = Payload::json(&json!({ "kind": kind, "plugin_id": PLUGIN_ID }))
        {
            let _ = ctx.emit(topics::UI_UPDATED, payload).await;
        }
    }

    async fn dispatch(
        &self,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        if service != SERVICE_NAME {
            return Err(KernelError::ServiceNotFound(service.to_owned()));
        }
        if let Some(res) = self.dispatch_routing(method, &input).await {
            return res;
        }
        self.dispatch_admin(method, input).await
    }

    async fn dispatch_routing(
        &self,
        method: &str,
        input: &Payload,
    ) -> Option<Result<Payload, KernelError>> {
        match method {
            contracts::ACQUIRE_ACCOUNT => Some(self.handle_acquire_account(input.clone()).await),
            contracts::START_AVAILABILITY => {
                Some(self.handle_start_availability(input.clone()).await)
            }
            contracts::REPORT_OUTCOME => Some(self.handle_report_outcome(input.clone()).await),
            contracts::PUBLISH_READING => Some(self.handle_publish_reading(input.clone()).await),
            contracts::CLEAR_SESSION_AFFINITY => {
                Some(self.handle_clear_session_affinity(input.clone()).await)
            }
            contracts::SET_SOFT_PIN => Some(self.handle_set_soft_pin(input.clone())),
            contracts::CLEAR_SOFT_PIN => Some(self.handle_clear_soft_pin(input.clone())),
            contracts::ROUTING_SNAPSHOT => Some(self.handle_routing_snapshot(input.clone())),
            _ => None,
        }
    }

    async fn dispatch_admin(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            contracts::REGISTER_PROVIDER => self.handle_register_provider(input).await,
            contracts::UNREGISTER_PLUGIN => self.handle_unregister_plugin(input).await,
            contracts::LIST_ACCOUNT_PROVIDERS => self.handle_list_account_providers(),
            contracts::SET_ACCOUNT_STATE => self.handle_set_account_state(input).await,
            contracts::UPSERT_ACCOUNT => self.handle_upsert_account(input).await,
            contracts::LIST_ACCOUNTS => self.handle_list_accounts(input),
            contracts::IMPORT_ACCOUNTS => self.handle_import_accounts(input).await,
            contracts::ACCOUNT_REMOVE => self.handle_account_remove(input).await,
            contracts::ACCOUNT_SET_PREFERRED => self.handle_account_set_preferred(input).await,
            contracts::ACCOUNT_CLEAR_LIMIT => self.handle_account_clear_limit(input).await,
            contracts::LIST_MODELS => self.handle_list_models(input).await,
            "render_ui" => self.handle_render_ui(input).await,
            "ui_action" => self.handle_ui_action(input).await,
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unsupported method {SERVICE_NAME}.{other}"),
            )),
        }
    }

    async fn handle_register_provider(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: RegisterProviderReq = input.parse_json()?;
        self.registry.register(req.plugin_id, req.provider)?;
        self.emit_ui_updated("accounts.provider_registered").await;
        Ok(Payload::empty())
    }

    async fn handle_unregister_plugin(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: UnregisterPluginReq = input.parse_json()?;
        if self.registry.unregister_plugin(&req.plugin_id)? > 0 {
            self.emit_ui_updated("accounts.provider_unregistered").await;
        }
        Ok(Payload::empty())
    }

    fn handle_list_account_providers(&self) -> Result<Payload, KernelError> {
        let providers = self.registry.list()?;
        Payload::json(&ListAccountProvidersRes { providers })
    }

    async fn handle_acquire_account(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AcquireAccountReq = input.parse_json()?;
        let quota_handoff = self.supports_quota_handoff(&req.provider_id)?;
        let ctx = self.ctx.get();
        let res = self
            .quota
            .acquire_account(ctx.as_ref(), req, now_unix_ms(), quota_handoff)
            .await
            .map_err(quota_to_kernel_err)?;
        Payload::json(&res)
    }

    async fn handle_start_availability(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: StartAvailabilityRequest = input.parse_json()?;
        let quota_handoff = self.supports_quota_handoff(&req.provider_id)?;
        let res = self
            .quota
            .start_availability(&req, quota_handoff, now_unix_ms())
            .unwrap_or(StartAvailability::NotDeferred);
        Payload::json(&res)
    }

    async fn handle_report_outcome(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ReportOutcomeReq = input.parse_json()?;
        let quota_handoff = self.supports_quota_handoff(&req.provider_id)?;
        let ctx = self.ctx.get();
        let res = self
            .quota
            .report_outcome(ctx.as_ref(), req, now_unix_ms(), quota_handoff)
            .await
            .map_err(quota_to_kernel_err)?;
        Payload::json(&res)
    }

    fn supports_quota_handoff(&self, provider_id: &str) -> Result<bool, KernelError> {
        Ok(self
            .registry
            .get(provider_id)?
            .is_some_and(|p| p.supports_quota_handoff()))
    }

    async fn handle_publish_reading(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: PublishReadingReq = input.parse_json()?;
        let updated = self
            .quota
            .publish_reading(&req.account_id, req.reading)
            .map_err(quota_to_kernel_err)?;
        if updated {
            self.emit_ui_updated("accounts.usage").await;
        }
        Ok(Payload::empty())
    }

    async fn handle_clear_session_affinity(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ClearSessionAffinityReq = input.parse_json()?;
        match req.provider_id.as_deref() {
            Some(provider_id) => self
                .store
                .clear_session_affinity(&req.session_id, provider_id)
                .await
                .map_err(store_to_kernel_err)?,
            None => self
                .store
                .clear_session(&req.session_id)
                .await
                .map_err(store_to_kernel_err)?,
        }
        Ok(Payload::empty())
    }

    fn handle_set_soft_pin(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SetSoftPinReq = input.parse_json()?;
        self.quota
            .set_soft_pin(req.session_id, req.provider_id, req.account_id)
            .map_err(quota_to_kernel_err)?;
        Ok(Payload::empty())
    }

    fn handle_clear_soft_pin(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ClearSoftPinReq = input.parse_json()?;
        self.quota
            .clear_soft_pin(&req.session_id, &req.provider_id)
            .map_err(quota_to_kernel_err)?;
        Ok(Payload::empty())
    }

    fn handle_routing_snapshot(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: RoutingSnapshotReq = input.parse_json()?;
        let accounts = self
            .quota
            .routing_snapshot(&req.provider_id, &req.model, now_unix_secs())
            .map_err(quota_to_kernel_err)?;
        Payload::json(&RoutingSnapshotRes { accounts })
    }

    async fn handle_set_account_state(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SetAccountStateReq = input.parse_json()?;
        self.store
            .set_account_state(&req.account_id, req.state, req.reason, now_unix_secs())
            .await
            .map_err(store_to_kernel_err)?;
        self.emit_ui_updated("accounts.state_changed").await;
        Ok(Payload::empty())
    }

    async fn handle_upsert_account(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: UpsertAccountReq = input.parse_json()?;
        self.store
            .upsert_account(req, now_unix_secs())
            .await
            .map_err(store_to_kernel_err)?;
        self.emit_ui_updated("accounts.upserted").await;
        Ok(Payload::empty())
    }

    fn handle_list_accounts(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ListAccountsReq = if input.body.is_empty() {
            ListAccountsReq::default()
        } else {
            input.parse_json()?
        };
        let accounts = self
            .store
            .list_summaries(req.provider_id.as_deref())
            .map_err(store_to_kernel_err)?;
        Payload::json(&ListAccountsRes { accounts })
    }

    async fn handle_import_accounts(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ImportAccountsReq = input.parse_json()?;
        self.store
            .import_accounts(req)
            .await
            .map_err(store_to_kernel_err)?;
        self.emit_ui_updated("accounts.imported").await;
        Ok(Payload::empty())
    }

    async fn handle_account_remove(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountIdReq = input.parse_json()?;
        self.remove_account_internal(&req.account_id).await?;
        self.emit_ui_updated("accounts.removed").await;
        Ok(Payload::empty())
    }

    async fn handle_account_set_preferred(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountSetPreferredReq = input.parse_json()?;
        self.set_preferred_internal(&req.account_id, req.preferred)
            .await?;
        self.emit_ui_updated("accounts.preferred_changed").await;
        Ok(Payload::empty())
    }

    async fn handle_account_clear_limit(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountIdReq = input.parse_json()?;
        self.clear_limit_internal(&req.account_id).await?;
        self.emit_ui_updated("accounts.limit_cleared").await;
        Ok(Payload::empty())
    }

    async fn handle_list_models(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ListModelsReq = input.parse_json()?;
        let provider = self
            .registry
            .get(&req.provider_id)?
            .ok_or_else(|| {
                KernelError::plugin(
                    "unknown_provider",
                    format!("unknown provider '{}'", req.provider_id),
                )
            })?;
        let ctx = self
            .ctx
            .get()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.accounts is not mounted"))?;
        ctx.call_service(&provider.service, contracts::LIST_MODELS, Payload::json(&req)?)
            .await
    }

    pub(crate) async fn remove_account_internal(
        &self,
        account_id: &str,
    ) -> Result<(), KernelError> {
        let account = self
            .store
            .get_account(account_id)
            .map_err(store_to_kernel_err)?
            .ok_or_else(|| store_to_kernel_err(StoreError::NotFound(account_id.to_owned())))?;
        if let Some(provider) = self.registry.get(&account.provider_id)?
            && let Some(ctx) = self.ctx.get()
        {
            let body = contracts::DeleteAccountCredentialsReq {
                provider_id: account.provider_id,
                account_id: account.id,
            };
            if let Ok(payload) = Payload::json(&body) {
                let _ = ctx
                    .call_service(
                        &provider.service,
                        contracts::ACCOUNT_DELETE_CREDENTIALS,
                        payload,
                    )
                    .await;
            }
        }
        self.store
            .delete_account(account_id)
            .await
            .map_err(store_to_kernel_err)?;
        self.quota
            .evict_account(account_id)
            .map_err(quota_to_kernel_err)?;
        Ok(())
    }

    pub(crate) async fn set_preferred_internal(
        &self,
        account_id: &str,
        preferred: bool,
    ) -> Result<(), KernelError> {
        let account = self
            .store
            .get_account(account_id)
            .map_err(store_to_kernel_err)?
            .ok_or_else(|| store_to_kernel_err(StoreError::NotFound(account_id.to_owned())))?;
        if preferred {
            self.store
                .set_preference(&account.provider_id, account_id)
                .await
                .map_err(store_to_kernel_err)?;
            self.quota
                .clear_limit(account_id)
                .await
                .map_err(quota_to_kernel_err)?;
        } else if self
            .store
            .get_preference(&account.provider_id)
            .map_err(store_to_kernel_err)?
            .as_deref()
            == Some(account_id)
        {
            self.store
                .clear_preference(&account.provider_id)
                .await
                .map_err(store_to_kernel_err)?;
        }
        Ok(())
    }

    pub(crate) async fn clear_limit_internal(&self, account_id: &str) -> Result<(), KernelError> {
        self.quota
            .clear_limit(account_id)
            .await
            .map_err(quota_to_kernel_err)?;
        if let Some(ctx) = self.ctx.get() {
            let _ = ctx
                .emit(contracts::LIMIT_CLEARED_EVENT, Payload::empty())
                .await;
        }
        Ok(())
    }
}

impl PluginInstance for DynaAccountsPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: PLUGIN_VERSION.to_owned(),
            provides: vec![SERVICE_NAME.to_owned()],
            requires: vec![services::STORAGE.to_owned(), "service.ui.shell".to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE_NAME)?;
            self.ctx.set(ctx.clone());
            let skipped = self.store.load().await.map_err(store_to_kernel_err)?;
            for id in &skipped {
                eprintln!(
                    "[{PLUGIN_ID}][warn] account {id} has a value this build cannot read; its keys were left as they are"
                );
            }
            ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            ctx.subscribe(topics::PLUGIN_DEACTIVATED)?;
            ui::register(&ctx).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if let Some(ctx) = self.ctx.take() {
                ui::unregister(&ctx).await;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move { self.dispatch(service, method, input).await })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic == TOPIC_SESSION_CLOSED {
                let event: SessionClosedEvent = data.parse_json()?;
                for session_id in event.closed {
                    let _ = self.store.clear_session(&session_id).await;
                    let _ = self.quota.clear_session_soft_pins(&session_id);
                }
            } else if topic == topics::PLUGIN_DEACTIVATED
                && let Ok(event) = data.parse_json::<PluginDeactivatedEvent>()
                && self.registry.unregister_plugin(&event.plugin_id)? > 0
            {
                self.emit_ui_updated("accounts.provider_unregistered").await;
            }
            Ok(())
        })
    }
}

fn store_to_kernel_err(err: StoreError) -> KernelError {
    let code = match &err {
        StoreError::NotFound(_) => "not_found",
        StoreError::ProviderMismatch { .. } => "provider_mismatch",
        StoreError::StateConflict(_) => "state_conflict",
        StoreError::ReservedAccountId(_) => contracts::ReservedAccountId::CODE,
        StoreError::Storage(_)
        | StoreError::Encode(_)
        | StoreError::NotMounted
        | StoreError::LockPoisoned => "store_error",
    };
    KernelError::plugin(code, err.to_string())
}

fn quota_to_kernel_err(err: QuotaError) -> KernelError {
    let code = match &err {
        QuotaError::NoAccounts(_) => "no_accounts",
        QuotaError::Cooldown { .. } => "cooldown",
        QuotaError::AllSpent { .. } => "quota_spent",
        QuotaError::Store(_) => "store_error",
        QuotaError::LockPoisoned => "lock_poisoned",
    };
    KernelError::plugin(code, err.to_string())
}
