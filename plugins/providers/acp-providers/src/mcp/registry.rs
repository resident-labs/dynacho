use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use dyna_accounts_contracts::NativeSessionOwner;
use dyna_session_contracts::{BoxedToolExclusions, BoxedToolExclusionsStatus};

use crate::host::HostError;
use crate::tool_telemetry::ToolTelemetry;
use crate::vendor::AcpVendor;

use super::{constant_time_eq, tool_is_excluded};

pub(crate) struct ActiveMidTurn {
    turn_id: u64,
    next_step: u32,
    closed: bool,
    cancel_requested: Arc<AtomicBool>,
}

pub(crate) type MidTurnSlot = Arc<Mutex<Option<ActiveMidTurn>>>;

#[derive(Clone)]
pub(crate) struct SessionMcpAuth {
    pub bearer: Option<String>,
    pub vendor: Arc<dyn AcpVendor>,
    pub in_flight: Arc<AtomicUsize>,
    pub policy_exclusions: Vec<String>,
    pub discovered_extra_mcp_tools: Vec<String>,
    pub direct_tool: Option<String>,
    pub owner: Option<NativeSessionOwner>,
    pub telemetry: Option<Arc<ToolTelemetry>>,
    pub mid_turn: MidTurnSlot,
}

impl SessionMcpAuth {
    pub(crate) fn is_mcp_excluded(&self, name: &str) -> bool {
        tool_is_excluded(name, &self.policy_exclusions)
            || tool_is_excluded(name, &self.discovered_extra_mcp_tools)
    }

    pub(crate) fn mcp_exclusions(&self) -> Vec<String> {
        self.policy_exclusions
            .iter()
            .chain(self.discovered_extra_mcp_tools.iter())
            .cloned()
            .collect()
    }

    pub(crate) fn capture_mid_turn(&self) -> Option<u64> {
        let guard = self.mid_turn.lock().unwrap_or_else(|e| e.into_inner());
        let active = guard.as_ref()?;
        (!active.closed && !active.cancel_requested.load(Ordering::SeqCst)).then_some(active.turn_id)
    }

    pub(crate) fn next_mid_turn_step(&self, expected_turn_id: u64) -> Option<(u64, u32)> {
        let mut guard = self.mid_turn.lock().unwrap_or_else(|e| e.into_inner());
        let active = guard.as_mut()?;
        if active.turn_id != expected_turn_id
            || active.closed
            || active.cancel_requested.load(Ordering::SeqCst)
        {
            return None;
        }
        let step = active.next_step;
        active.next_step = active.next_step.saturating_add(1);
        Some((active.turn_id, step))
    }
}

#[derive(Default)]
pub(crate) struct McpRegistry {
    sessions: Arc<RwLock<HashMap<String, SessionMcpAuth>>>,
    closing: AtomicBool,
}

impl McpRegistry {
    #[cfg(test)]
    pub(crate) fn insert(&self, session_id: String, auth: SessionMcpAuth) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id, auth);
    }

    pub(crate) fn begin_unmount(&self) {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        self.closing.store(true, Ordering::SeqCst);
        sessions.retain(|_, auth| {
            if auth.in_flight.load(Ordering::SeqCst) == 0 {
                false
            } else {
                auth.bearer = None;
                true
            }
        });
    }

    pub(crate) fn revoke_or_remove(&self, session_id: &str) {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        if let Some(auth) = sessions.get_mut(session_id) {
            if auth.in_flight.load(Ordering::SeqCst) == 0 {
                sessions.remove(session_id);
            } else {
                auth.bearer = None;
            }
        }
    }

    pub(crate) fn boxed_tool_exclusions(&self, session_id: &str) -> BoxedToolExclusions {
        let sessions = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        let Some(auth) = sessions.get(session_id) else {
            return BoxedToolExclusions {
                session_id: session_id.to_owned(),
                status: BoxedToolExclusionsStatus::Denied {
                    reason: "No active CLI session registration exists for this session."
                        .to_owned(),
                },
            };
        };
        if auth.bearer.is_none() {
            return BoxedToolExclusions {
                session_id: session_id.to_owned(),
                status: BoxedToolExclusionsStatus::Denied {
                    reason: "The CLI session registration was revoked before boxed tool launch."
                        .to_owned(),
                },
            };
        }
        if auth.in_flight.load(Ordering::SeqCst) == 0 {
            return BoxedToolExclusions {
                session_id: session_id.to_owned(),
                status: BoxedToolExclusionsStatus::Denied {
                    reason: "No authenticated CLI tool call is in flight for this session."
                        .to_owned(),
                },
            };
        }
        BoxedToolExclusions {
            session_id: session_id.to_owned(),
            status: BoxedToolExclusionsStatus::Bound {
                policy_exclusions: auth.policy_exclusions.clone(),
            },
        }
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
            .map(SessionMcpAuth::mcp_exclusions)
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
            if auth.direct_tool.is_some()
                && ((auth.bearer.is_some() && auth.owner.is_none())
                    || auth.in_flight.load(Ordering::SeqCst) > 0)
            {
                return Err(HostError::new(
                    "provider_in_flight",
                    "CLI work is still in flight.",
                ));
            }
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
        if self.closing.load(Ordering::SeqCst) {
            return Err(HostError::new(
                "provider_unmounting",
                "The CLI provider is shutting down.",
            ));
        }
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

    pub(crate) fn enter_cli(
        &self,
        sid: &str,
        token: &str,
    ) -> Option<(SessionMcpAuth, InFlightGuard)> {
        let sessions = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        if self.closing.load(Ordering::SeqCst) {
            return None;
        }
        let auth = sessions.get(sid)?;
        if !constant_time_eq(token.as_bytes(), auth.bearer.as_deref()?.as_bytes()) {
            return None;
        }
        Some((
            auth.clone(),
            InFlightGuard::enter(&self.sessions, sid, &auth.in_flight),
        ))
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

    pub(crate) fn begin_turn(
        &self,
        session_id: &str,
        turn_id: u64,
        cancel_requested: &Arc<AtomicBool>,
    ) -> Option<MidTurnGuard> {
        let slot = self
            .sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(session_id)
            .map(|auth| Arc::clone(&auth.mid_turn))?;
        let mut guard = slot.lock().unwrap_or_else(|err| err.into_inner());
        *guard = Some(ActiveMidTurn {
            turn_id,
            next_step: 1,
            closed: false,
            cancel_requested: Arc::clone(cancel_requested),
        });
        drop(guard);
        Some(MidTurnGuard { slot, turn_id })
    }
}

pub(crate) struct MidTurnGuard {
    slot: MidTurnSlot,
    turn_id: u64,
}

impl MidTurnGuard {
    pub(crate) fn close(&mut self) {
        let mut guard = self.slot.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(active) = guard.as_mut().filter(|a| a.turn_id == self.turn_id) {
            active.closed = true;
            *guard = None;
        }
    }
}

impl Drop for MidTurnGuard {
    fn drop(&mut self) {
        self.close();
    }
}

fn check_turnover(auth: &SessionMcpAuth, incoming_tool: Option<&str>) -> Result<(), HostError> {
    if auth.in_flight.load(Ordering::SeqCst) > 0
        || ((auth.direct_tool.is_some() || incoming_tool.is_some())
            && auth.bearer.is_some()
            && auth.owner.is_none())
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
        if let Some(auth) = sessions.get_mut(self.session_id)
            && auth.bearer.is_some()
            && Arc::ptr_eq(&auth.in_flight, &self.in_flight)
        {
            if auth.in_flight.load(Ordering::SeqCst) == 0 {
                sessions.remove(self.session_id);
            } else {
                auth.bearer = None;
            }
        }
    }
}

pub(crate) struct InFlightGuard {
    sessions: Arc<RwLock<HashMap<String, SessionMcpAuth>>>,
    session_id: String,
    in_flight: Arc<AtomicUsize>,
}

impl InFlightGuard {
    fn enter(
        sessions: &Arc<RwLock<HashMap<String, SessionMcpAuth>>>,
        session_id: &str,
        counter: &Arc<AtomicUsize>,
    ) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self {
            sessions: Arc::clone(sessions),
            session_id: session_id.to_owned(),
            in_flight: Arc::clone(counter),
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
            if sessions.get(&self.session_id).is_some_and(|auth| {
                auth.bearer.is_none()
                    && Arc::ptr_eq(&auth.in_flight, &self.in_flight)
                    && auth.in_flight.load(Ordering::SeqCst) == 0
            }) {
                sessions.remove(&self.session_id);
            }
        }
    }
}
