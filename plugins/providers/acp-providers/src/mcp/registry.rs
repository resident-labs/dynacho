use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use dyna_accounts_contracts::NativeSessionOwner;

use crate::boxed_mcp::{BoxedRuns, Grant, IssueReq};
use crate::host::HostError;
use crate::tool_telemetry::ToolTelemetry;
use crate::vendor::AcpVendor;

use super::constant_time_eq;

#[derive(Clone)]
pub(crate) struct SessionMcpAuth {
    pub bearer: Option<String>,
    pub vendor: Arc<dyn AcpVendor>,
    pub in_flight: Arc<AtomicUsize>,
    pub excluded_tools: Vec<String>,
    pub direct_tool: Option<String>,
    pub owner: Option<NativeSessionOwner>,
    pub telemetry: Option<Arc<ToolTelemetry>>,
}

#[derive(Default)]
pub(crate) struct McpRegistry {
    sessions: RwLock<HashMap<String, SessionMcpAuth>>,
    pub(crate) boxed: BoxedRuns,
}

impl McpRegistry {
    pub(crate) fn boxed_tool_exclusions(&self, session_id: &str) -> Vec<String> {
        self.sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(session_id)
            .map_or_else(Vec::new, |auth| auth.excluded_tools.clone())
    }

    pub(crate) fn issue_boxed(&self, base_url: &str, input: IssueReq) -> Result<Grant, HostError> {
        let _sessions = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        self.boxed.issue(base_url, input)
    }

    #[cfg(test)]
    pub(crate) fn insert(&self, session_id: String, auth: SessionMcpAuth) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id, auth);
    }

    pub(crate) fn remove(&self, session_id: &str) {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        sessions.remove(session_id);
        self.boxed.revoke_session(session_id);
    }

    pub(crate) fn reuse_exclusions(
        &self,
        session_id: &str,
        in_flight: &Arc<AtomicUsize>,
        direct_tool: Option<&str>,
    ) -> Option<Vec<String>> {
        self.sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(session_id)
            .filter(|auth| {
                auth.bearer.is_some()
                    && Arc::ptr_eq(&auth.in_flight, in_flight)
                    && auth.direct_tool.as_deref() == direct_tool
            })
            .map(|auth| auth.excluded_tools.clone())
    }

    pub(crate) fn resume_matches(
        &self,
        session_id: &str,
        (provider, account, native): (&str, &str, &str),
        direct_tool: Option<&str>,
    ) -> bool {
        self.sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(session_id)
            .is_none_or(|auth| {
                auth.bearer.is_some()
                    && auth.direct_tool.as_deref() == direct_tool
                    && auth.owner.as_ref().is_some_and(|owner| {
                        owner.provider_id == provider
                            && owner.account_id == account
                            && owner.native_session_id == native
                    })
            })
    }

    pub(crate) fn retire_cli(
        &self,
        session_id: &str,
        owner: Option<&NativeSessionOwner>,
    ) -> Result<(), HostError> {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        if let Some(auth) = sessions.get_mut(session_id) {
            check_turnover(auth, None)?;
            if auth.owner.is_some() && auth.owner.as_ref() != owner {
                return Err(HostError::new(
                    "conversation_owner_mismatch",
                    "The CLI bearer belongs to a different conversation.",
                ));
            }
            if auth.in_flight.load(Ordering::SeqCst) == 0 {
                sessions.remove(session_id);
            } else {
                auth.bearer = None;
            }
        }
        Ok(())
    }

    pub(crate) fn begin_launch<'a>(
        &'a self,
        session_id: &'a str,
        auth: SessionMcpAuth,
    ) -> Result<PendingMcp<'a>, HostError> {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        if let Some(old) = sessions.get(session_id) {
            check_turnover(old, auth.direct_tool.as_deref())?;
        }
        let in_flight = Arc::clone(&auth.in_flight);
        sessions.insert(session_id.to_owned(), auth);
        Ok(PendingMcp {
            registry: self,
            session_id,
            in_flight,
            committed: false,
        })
    }

    pub(super) fn enter_cli(
        &self,
        sid: &str,
        token: &str,
    ) -> Option<(SessionMcpAuth, InFlightGuard)> {
        let sessions = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        let auth = sessions.get(sid)?;
        if !constant_time_eq(token.as_bytes(), auth.bearer.as_deref()?.as_bytes()) {
            return None;
        }
        Some((auth.clone(), InFlightGuard::enter(&auth.in_flight)))
    }

    #[cfg(test)]
    pub(crate) fn session_telemetry(&self, session_id: &str) -> Option<Arc<ToolTelemetry>> {
        self.sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(session_id)?
            .telemetry
            .clone()
    }

    pub(crate) fn reset_session_telemetry(&self, session_id: &str) -> Option<Arc<ToolTelemetry>> {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        let telemetry = sessions.get_mut(session_id)?.telemetry.as_mut()?;
        *telemetry = Arc::default();
        Some(Arc::clone(telemetry))
    }
}

fn check_turnover(auth: &SessionMcpAuth, incoming_tool: Option<&str>) -> Result<(), HostError> {
    if (auth.direct_tool.is_some() || incoming_tool.is_some())
        && ((auth.bearer.is_some() && auth.owner.is_none())
            || auth.in_flight.load(Ordering::SeqCst) > 0)
    {
        return Err(HostError::new(
            "provider_in_flight",
            "CLI work is still in flight.",
        ));
    }
    Ok(())
}

pub(crate) struct PendingMcp<'a> {
    registry: &'a McpRegistry,
    session_id: &'a str,
    pub(crate) in_flight: Arc<AtomicUsize>,
    committed: bool,
}

impl PendingMcp<'_> {
    pub(crate) fn finish(mut self, owner: NativeSessionOwner) -> Result<(), HostError> {
        let mut sessions = self
            .registry
            .sessions
            .write()
            .unwrap_or_else(|err| err.into_inner());
        let Some(auth) = sessions
            .get_mut(self.session_id)
            .filter(|auth| auth.bearer.is_some() && Arc::ptr_eq(&auth.in_flight, &self.in_flight))
        else {
            return Err(HostError::new(
                "cli_bearer_retired",
                "The CLI credential was retired during setup.",
            ));
        };
        auth.owner = Some(owner);
        self.committed = true;
        Ok(())
    }
}

impl Drop for PendingMcp<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut sessions = self
            .registry
            .sessions
            .write()
            .unwrap_or_else(|err| err.into_inner());
        if sessions.get(self.session_id).is_some_and(|auth| {
            auth.bearer.is_some() && Arc::ptr_eq(&auth.in_flight, &self.in_flight)
        }) {
            sessions.remove(self.session_id);
        }
    }
}

pub(super) struct InFlightGuard(Arc<AtomicUsize>);

impl InFlightGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
