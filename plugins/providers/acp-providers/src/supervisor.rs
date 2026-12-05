use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dyna_accounts_contracts::{
    CLEAR_SESSION_AFFINITY, ClearSessionAffinityReq, LIST_ACCOUNTS, ListAccountsReq,
    ListAccountsRes, NativeSessionOwner, ResetAccountConversationReq,
};
use nacho_contracts::agent::ClearRes;
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;
use nacho_contracts::tools::TurnStatusRes;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::client::SessionClient;
use crate::host::{Host, HostError, call_json, call_void, kv_delete, kv_get, kv_put};
use crate::manifest::{ACCOUNTS_SERVICE, NS};
use crate::mcp::McpRegistry;
use crate::session_binding;

pub(crate) const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const DEFAULT_REAP_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const DEFAULT_CANCEL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(crate) struct ManagedSession {
    pub client: Arc<SessionClient>,
    pub acp_session_id: String,
    pub account_id: String,
    pub provider_id: String,
    pub applied_model: Arc<Mutex<String>>,
    pub in_flight_prompts: Arc<AtomicUsize>,
    pub in_flight_mcp: Arc<AtomicUsize>,
    pub last_activity: Arc<Mutex<Instant>>,
    pub running_step: Arc<AtomicU32>,
    pub supports_vision: Arc<AtomicBool>,
    pub cancel_requested: Arc<AtomicBool>,
}

impl ManagedSession {
    pub(crate) fn owner(&self) -> NativeSessionOwner {
        NativeSessionOwner {
            provider_id: self.provider_id.clone(),
            account_id: self.account_id.clone(),
            native_session_id: self.acp_session_id.clone(),
        }
    }

    pub(crate) fn is_in_flight(&self) -> bool {
        self.in_flight_prompts.load(Ordering::SeqCst) > 0
            || self.in_flight_mcp.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn require_idle(&self) -> Result<(), HostError> {
        if self.is_in_flight() {
            return Err(HostError::new(
                "provider_in_flight",
                "CLI work is still in flight.",
            ));
        }
        Ok(())
    }

    pub(crate) fn is_idle(&self, idle_timeout: Duration) -> bool {
        if self.is_in_flight() {
            return false;
        }
        self.last_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
            >= idle_timeout
    }

    pub(crate) fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    pub(crate) fn enter_prompt(&self) -> PromptGuard {
        self.in_flight_prompts.fetch_add(1, Ordering::SeqCst);
        self.touch();
        PromptGuard {
            counter: Arc::clone(&self.in_flight_prompts),
            last_activity: Arc::clone(&self.last_activity),
            cancel_requested: Arc::clone(&self.cancel_requested),
        }
    }
}

pub(crate) struct PromptGuard {
    counter: Arc<AtomicUsize>,
    last_activity: Arc<Mutex<Instant>>,
    cancel_requested: Arc<AtomicBool>,
}

impl Drop for PromptGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
        self.cancel_requested.store(false, Ordering::SeqCst);
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
}

#[derive(Default)]
pub(crate) struct Supervisor {
    sessions: Mutex<HashMap<String, ManagedSession>>,
    starting: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

pub(crate) struct StartupToken<'a> {
    supervisor: &'a Supervisor,
    session_id: String,
    cancelled: Arc<AtomicBool>,
}

impl StartupToken<'_> {
    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn cancelled_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }
}

impl Drop for StartupToken<'_> {
    fn drop(&mut self) {
        let mut starting = self
            .supervisor
            .starting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if starting
            .get(&self.session_id)
            .is_some_and(|flag| Arc::ptr_eq(flag, &self.cancelled))
        {
            starting.remove(&self.session_id);
        }
    }
}

impl Supervisor {
    pub(crate) fn get(&self, session_id: &str) -> Option<ManagedSession> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    pub(crate) fn insert(&self, session_id: String, managed: ManagedSession) -> Option<ManagedSession> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id, managed)
    }

    pub(crate) fn remove(&self, session_id: &str) -> Option<ManagedSession> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
    }

    pub(crate) fn turn_status(&self, session_id: &str) -> TurnStatusRes {
        match self.get(session_id) {
            Some(managed) => TurnStatusRes {
                session_id: session_id.to_owned(),
                running: managed.in_flight_prompts.load(Ordering::SeqCst) > 0,
                step: managed.running_step.load(Ordering::Relaxed),
                detail: None,
            },
            None => TurnStatusRes {
                session_id: session_id.to_owned(),
                running: false,
                step: 0,
                detail: None,
            },
        }
    }

    pub(crate) async fn reap_idle(&self, idle_timeout: Duration) -> Vec<String> {
        let doomed: Vec<(String, ManagedSession)> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = guard
                .iter()
                .filter(|(_, m)| m.is_idle(idle_timeout))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| guard.remove(&k).map(|m| (k, m)))
                .collect()
        };
        let mut reaped = Vec::with_capacity(doomed.len());
        for (sid, managed) in doomed {
            let _ = managed.client.kill().await;
            reaped.push(sid);
        }
        reaped
    }

    pub(crate) fn begin_startup(&self, session_id: &str) -> StartupToken<'_> {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.starting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_owned(), Arc::clone(&cancelled));
        StartupToken {
            supervisor: self,
            session_id: session_id.to_owned(),
            cancelled,
        }
    }

    pub(crate) async fn cancel_turn(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<(), HostError> {
        let startup = self
            .starting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned();
        if let Some(starting) = startup {
            starting.store(true, Ordering::SeqCst);
        }
        let Some(managed) = self.get(session_id) else {
            return Ok(());
        };
        if managed.in_flight_prompts.load(Ordering::SeqCst) > 0 {
            managed.cancel_requested.store(true, Ordering::SeqCst);
            if managed.in_flight_prompts.load(Ordering::SeqCst) == 0 {
                managed.cancel_requested.store(false, Ordering::SeqCst);
            }
        }
        let _ = managed.client.session_cancel(&managed.acp_session_id).await;
        let deadline = Instant::now() + timeout;
        while managed.in_flight_prompts.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if managed.in_flight_prompts.load(Ordering::SeqCst) > 0
            && let Some(removed) = self.remove(session_id)
        {
            let _ = removed.client.kill().await;
        }
        Ok(())
    }

    pub(crate) async fn clear<H: Host + ?Sized>(
        &self,
        host: &H,
        session_id: &str,
    ) -> Result<ClearRes, HostError> {
        let had_persisted = persisted_acp_session(host, session_id).await?.is_some();
        session_binding::clear_prompt(host, session_id).await?;
        kv_delete(host, NS, &acp_sid_key(session_id)).await?;
        let _ = call_void(
            host,
            ACCOUNTS_SERVICE,
            CLEAR_SESSION_AFFINITY,
            &ClearSessionAffinityReq {
                session_id: session_id.to_owned(),
                provider_id: None,
            },
        )
        .await;
        let removed = self.remove(session_id);
        let cleared = had_persisted || removed.is_some();
        if let Some(managed) = removed {
            let _ = managed.client.kill().await;
        }
        Ok(ClearRes {
            session_id: session_id.to_owned(),
            cleared,
        })
    }

    pub(crate) async fn reusable_session_id<H: Host + ?Sized>(
        &self,
        host: &H,
        session_id: &str,
        (provider_id, account_id): (&str, &str),
        require_reset: bool,
    ) -> Result<Option<String>, HostError> {
        let live = self.get(session_id);
        if require_reset && let Some(live) = &live {
            check_owner(
                (&live.provider_id, &live.account_id),
                (provider_id, account_id),
            )?;
        }
        let Some(record) = persisted_acp_session(host, session_id).await? else {
            return Ok(None);
        };
        if !require_reset && record.account_id != account_id {
            return Ok(None);
        }
        let owner = record.owner_provider(host, live.as_ref()).await?;
        if owner.as_deref() != Some(provider_id) || record.account_id != account_id {
            if require_reset && owner.is_some() {
                return Err(owner_mismatch());
            }
            return Ok(None);
        }
        if record.provider_id.is_none() {
            save_acp_session(
                host,
                session_id,
                provider_id,
                account_id,
                &record.acp_session_id,
            )
            .await?;
        }
        Ok(Some(record.acp_session_id))
    }

    pub(crate) async fn reset_account_conversation<H: Host + ?Sized>(
        &self,
        host: &H,
        req: ResetAccountConversationReq,
        registry: &McpRegistry,
    ) -> Result<(), HostError> {
        let live = self.get(&req.session_id);
        if let Some(live) = &live {
            check_owner(
                (&live.provider_id, &live.account_id),
                (&req.provider_id, &req.account_id),
            )?;
            live.require_idle()?;
        }
        let persisted = persisted_acp_session(host, &req.session_id).await?;
        let owner = if let Some(record) = &persisted {
            let owner = record
                .verified_owner(host, live.as_ref())
                .await?
                .ok_or_else(|| {
                    HostError::new(
                        "conversation_owner_unknown",
                        "The legacy CLI conversation has no verifiable provider ownership.",
                    )
                })?;
            check_owner(
                (&owner.provider_id, &owner.account_id),
                (&req.provider_id, &req.account_id),
            )?;
            Some(owner)
        } else {
            live.as_ref().map(ManagedSession::owner)
        };
        registry.retire_cli(&req.session_id, owner.as_ref())?;
        if let Some(owner) = &owner {
            session_binding::abandon(host, &req.session_id, owner).await?;
        }
        session_binding::clear_prompt(host, &req.session_id).await?;
        call_void(
            host,
            ACCOUNTS_SERVICE,
            CLEAR_SESSION_AFFINITY,
            &ClearSessionAffinityReq {
                session_id: req.session_id.clone(),
                provider_id: Some(req.provider_id),
            },
        )
        .await?;
        if let Some(live) = live {
            live.client.kill().await?;
            self.remove(&req.session_id);
        }
        if persisted.is_some() {
            kv_delete(host, NS, &acp_sid_key(&req.session_id)).await?;
        }
        Ok(())
    }

    pub(crate) async fn stop_all(&self) {
        let all: Vec<ManagedSession> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, m)| m).collect()
        };
        for managed in all {
            let _ = managed.client.kill().await;
        }
    }
}

pub(crate) fn spawn_reaper(
    supervisor: Arc<Supervisor>,
    interval: Duration,
    idle_timeout: Duration,
) -> oneshot::Sender<()> {
    let (tx, mut rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            tokio::select! {
                _ = &mut rx => break,
                _ = ticker.tick() => {
                    let _ = supervisor.reap_idle(idle_timeout).await;
                }
            }
        }
    });
    tx
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedAcpSession {
    #[serde(default)]
    pub provider_id: Option<String>,
    pub account_id: String,
    pub acp_session_id: String,
}

fn check_owner(owner: (&str, &str), requested: (&str, &str)) -> Result<(), HostError> {
    if owner != requested {
        return Err(owner_mismatch());
    }
    Ok(())
}

fn owner_mismatch() -> HostError {
    HostError::new(
        "conversation_owner_mismatch",
        "The existing CLI conversation belongs to a different provider or account and must be reset first.",
    )
}

impl PersistedAcpSession {
    pub(crate) async fn verified_owner<H: Host + ?Sized>(
        &self,
        host: &H,
        live: Option<&ManagedSession>,
    ) -> Result<Option<NativeSessionOwner>, HostError> {
        Ok(self
            .owner_provider(host, live)
            .await?
            .map(|provider_id| NativeSessionOwner {
                provider_id,
                account_id: self.account_id.clone(),
                native_session_id: self.acp_session_id.clone(),
            }))
    }

    async fn owner_provider<H: Host + ?Sized>(
        &self,
        host: &H,
        live: Option<&ManagedSession>,
    ) -> Result<Option<String>, HostError> {
        if let Some(owner) = &self.provider_id {
            return Ok(Some(owner.clone()));
        }
        if let Some(live) = live.filter(|live| {
            live.acp_session_id == self.acp_session_id && live.account_id == self.account_id
        }) {
            return Ok(Some(live.provider_id.clone()));
        }
        if !self.account_id.is_empty() && self.account_id != DEFAULT_ACCOUNT_ID {
            let accounts: ListAccountsRes = call_json(
                host,
                ACCOUNTS_SERVICE,
                LIST_ACCOUNTS,
                &ListAccountsReq::default(),
            )
            .await?;
            let mut owners = accounts
                .accounts
                .into_iter()
                .filter(|account| account.id == self.account_id);
            if let Some(owner) = owners.next()
                && owners.next().is_none()
            {
                return Ok(Some(owner.provider_id));
            }
        }
        Ok(None)
    }
}

pub(crate) fn acp_sid_key(session_id: &str) -> String {
    format!("acp_sid:{session_id}")
}

pub(crate) async fn persisted_acp_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<PersistedAcpSession>, HostError> {
    kv_get(host, NS, &acp_sid_key(session_id)).await
}

pub(crate) async fn save_acp_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    provider_id: &str,
    account_id: &str,
    acp_session_id: &str,
) -> Result<(), HostError> {
    let record = PersistedAcpSession {
        provider_id: Some(provider_id.to_owned()),
        account_id: account_id.to_owned(),
        acp_session_id: acp_session_id.to_owned(),
    };
    kv_put(host, NS, &acp_sid_key(session_id), &record).await
}
